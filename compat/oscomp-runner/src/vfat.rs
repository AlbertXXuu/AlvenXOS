//! FAT volumes backed by a bounded block device region.

use alloc::{
    collections::BTreeMap,
    string::{String, ToString},
    sync::{Arc, Weak},
    vec::Vec,
};
use axerrno::{AxError, AxResult, LinuxError};
use axstd::sync::Mutex;
use fatfs::{IoBase, IoError, Read, Seek, SeekFrom, Write};

use crate::drivers::blockdev::DiskRegion;
use crate::memfs::{
    AttrChange, FileHandle, FileSystem, FileTimes, InodeFlags, Meta, TimeUpdate, Timestamp,
};
use chrono::{Datelike, Timelike};

#[derive(Clone, Copy, Debug)]
struct Clock;

fn fat_time(time: Timestamp) -> fatfs::DateTime {
    // FAT stores UTC dates from 1980-01-01 to 2107-12-31.
    let t = chrono::DateTime::from_timestamp(time.0.clamp(315532800, 4354819199), time.1).unwrap();
    fatfs::DateTime::new(
        fatfs::Date::new(t.year() as u16, t.month() as u16, t.day() as u16),
        fatfs::Time::new(
            t.hour() as u16,
            t.minute() as u16,
            t.second() as u16,
            (t.nanosecond() / 1_000_000) as u16,
        ),
    )
}

fn timestamp(date: fatfs::Date, hour: u16, min: u16, sec: u16) -> Timestamp {
    let datetime =
        chrono::NaiveDate::from_ymd_opt(date.year.into(), date.month.into(), date.day.into())
            .and_then(|d| d.and_hms_opt(hour.into(), min.into(), sec.into()));
    (datetime.map_or(0, |t| t.and_utc().timestamp()), 0)
}

impl fatfs::TimeProvider for Clock {
    fn get_current_date_time(&self) -> fatfs::DateTime {
        fat_time(crate::memfs::timestamp())
    }
    fn get_current_date(&self) -> fatfs::Date {
        self.get_current_date_time().date
    }
}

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

enum OpenLocation {
    Linked(String),
    Unlinked(FileHandle),
}

struct OpenFile {
    lease: Weak<FatFile>,
    location: OpenLocation,
}

/// Shared by all descriptors for one FAT inode, including across fork/dup.
#[derive(Debug)]
pub struct FatFile {
    filesystem: FileSystem,
    ino: u64,
}

impl FatFile {
    fn volume(&self) -> &Volume {
        self.filesystem.fat_volume().unwrap()
    }

    fn with<T>(
        &self,
        linked: impl FnOnce(&Volume, &str) -> AxResult<T>,
        unlinked: impl FnOnce(&FileHandle) -> AxResult<T>,
    ) -> AxResult<T> {
        let volume = self.volume();
        let open = volume.open.lock();
        match &open.get(&self.ino).ok_or(AxError::NotFound)?.location {
            OpenLocation::Linked(path) => linked(volume, path),
            OpenLocation::Unlinked(file) => unlinked(file),
        }
    }

    pub fn metadata(&self) -> Option<Meta> {
        self.with(
            |v, p| v.metadata(p).ok_or(AxError::NotFound),
            |f| Ok(f.metadata()),
        )
        .ok()
    }
    pub fn read_at(&self, offset: u64, count: usize) -> AxResult<Vec<u8>> {
        self.with(
            |v, p| v.read_at(p, offset, count),
            |f| f.read_at(offset, count),
        )
    }
    pub fn read_all(&self) -> Option<Vec<u8>> {
        self.with(
            |v, p| v.read_all(p).ok_or(AxError::Io),
            |f| f.read_all().ok_or(AxError::Io),
        )
        .ok()
    }
    pub fn write_at(&self, offset: Option<u64>, data: &[u8], limit: &crate::memfs::FileSizeLimit) -> AxResult<(usize, u64)> {
        self.with(
            |v, p| v.write_at(p, offset, data, limit),
            |f| f.write_at(offset, data, limit),
        )
    }
    pub fn set_times(&self, update: &TimeUpdate, cred: &crate::cred::Cred) -> AxResult {
        self.with(
            |v, p| {
                let mut meta = v.metadata(p).ok_or(AxError::NotFound)?;
                update.apply(&mut meta, InodeFlags::default(), cred)?;
                v.set_times(p, update)
            },
            |f| f.set_times(update, cred),
        )
    }
    pub fn set_attr(&self, change: AttrChange, cred: &crate::cred::Cred) -> AxResult {
        self.with(
            |v, p| v.set_attr(p, change, cred),
            |f| f.change_attr(change, cred),
        )
    }
    pub fn truncate(&self, len: usize, check: impl FnOnce(u64) -> AxResult) -> AxResult {
        let v = self.volume();
        let open = v.open.lock();
        match &open.get(&self.ino).ok_or(AxError::NotFound)?.location {
            OpenLocation::Linked(p) => v.truncate(p, len as u64, check),
            OpenLocation::Unlinked(f) => f.truncate_checked(len, check),
        }
    }
}
impl Drop for FatFile {
    fn drop(&mut self) {
        let mut open = self.volume().open.lock();
        if open
            .get(&self.ino)
            .is_some_and(|state| state.lease.strong_count() == 0)
        {
            open.remove(&self.ino);
        }
    }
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
    fs: Mutex<fatfs::FileSystem<Storage, Clock>>,
    inodes: Mutex<BTreeMap<u64, u64>>,
    open: Mutex<BTreeMap<u64, OpenFile>>,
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
        let fs = fatfs::FileSystem::new(storage, fatfs::FsOptions::new().time_provider(Clock))
            .map_err(|err| match err {
                fatfs::Error::Io(DiskError::Device(error)) => error,
                _ => AxError::InvalidInput,
            })?;
        Ok(Self {
            fs: Mutex::new(fs),
            inodes: Mutex::new(BTreeMap::new()),
            open: Mutex::new(BTreeMap::new()),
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

    pub fn write_at(&self, path: &str, offset: Option<u64>, data: &[u8], limit: &crate::memfs::FileSizeLimit) -> AxResult<(usize, u64)> {
        let fs = self.fs.lock();
        let mut file = fs.root_dir().open_file(path).map_err(as_fs_error)?;
        let size = file.seek(SeekFrom::End(0)).map_err(as_fs_error)?;
        let offset = offset.unwrap_or(size);
        let data = &data[..limit.allowed(offset, data.len())?];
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

    pub fn truncate(
        &self,
        path: &str,
        len: u64,
        check_growth: impl FnOnce(u64) -> AxResult,
    ) -> AxResult {
        let fs = self.fs.lock();
        let mut file = fs.root_dir().open_file(path).map_err(as_fs_error)?;
        let size = file.seek(SeekFrom::End(0)).map_err(as_fs_error)?;
        check_growth(size)?;
        if len > u32::MAX as u64 {
            return Err(LinuxError::EFBIG.into());
        }
        if len > size {
            pad_file(&mut file, len - size)?;
        } else if len < size {
            file.seek(SeekFrom::Start(len)).map_err(as_fs_error)?;
            file.truncate().map_err(as_fs_error)?;
        }
        file.flush().map_err(as_fs_error)
    }

    fn inode(&self, position: u64) -> u64 {
        use core::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(2);
        *self
            .inodes
            .lock()
            .entry(position)
            .or_insert_with(|| NEXT.fetch_add(1, Ordering::Relaxed))
    }

    pub fn metadata(&self, path: &str) -> Option<Meta> {
        let describe = |is_dir: bool, size: u64, readonly: bool, ino: u64, times: FileTimes| Meta {
            times,
            size,
            is_dir,
            ino,
            blocks: size.div_ceil(512),
            uid: 0,
            gid: 0,
            nlink: if is_dir { 2 } else { 1 },
            mode: match (is_dir, readonly) {
                (true, false) => 0o040755,
                (true, true) => 0o040555,
                (false, false) => 0o100644,
                (false, true) => 0o100444,
            },
        };
        if path.is_empty() {
            return Some(describe(true, 512, !self.writable, 1, FileTimes::default()));
        }
        let fs = self.fs.lock();
        let entry = fs.root_dir().entry(path).ok()?;
        let readonly = !self.writable
            || entry
                .attributes()
                .contains(fatfs::FileAttributes::READ_ONLY);
        let changed = entry.modified();
        let modify = timestamp(
            changed.date,
            changed.time.hour,
            changed.time.min,
            changed.time.sec,
        );
        let times = FileTimes {
            access: timestamp(entry.accessed(), 0, 0, 0),
            modify,
            change: modify,
        };
        Some(describe(
            entry.is_dir(),
            if entry.is_dir() { 512 } else { entry.len() },
            readonly,
            self.inode(entry.position()),
            times,
        ))
    }

    pub fn set_times(&self, path: &str, update: &TimeUpdate) -> AxResult {
        if path.is_empty() {
            return Err(AxError::OperationNotSupported);
        }
        let fs = self.fs.lock();
        let entry = fs.root_dir().entry(path).map_err(as_fs_error)?;
        entry
            .set_times(
                update.times[0].map(|t| fat_time(t).date),
                update.times[1].map(fat_time),
            )
            .map_err(as_fs_error)?;
        fs.sync().map_err(as_fs_error)
    }

    pub fn set_attr(&self, path: &str, change: AttrChange, cred: &crate::cred::Cred) -> AxResult {
        let mut meta = self.metadata(path).ok_or(AxError::NotFound)?;
        change.apply(&mut meta, cred)?;
        match change {
            AttrChange::Mode(mode) => self.chmod(path, mode),
            AttrChange::Ownership { .. } if meta.uid == 0 && meta.gid == 0 => Ok(()),
            _ => Err(LinuxError::EPERM.into()),
        }
    }

    pub fn pin(&self, filesystem: &FileSystem, path: &str) -> Option<Arc<FatFile>> {
        let mut open = self.open.lock();
        let meta = self.metadata(path)?;
        if meta.is_dir {
            return None;
        }
        if let Some(lease) = open.get(&meta.ino).and_then(|s| s.lease.upgrade()) {
            return Some(lease);
        }
        let lease = Arc::new(FatFile {
            filesystem: filesystem.clone(),
            ino: meta.ino,
        });
        open.insert(
            meta.ino,
            OpenFile {
                lease: Arc::downgrade(&lease),
                location: OpenLocation::Linked(path.to_string()),
            },
        );
        Some(lease)
    }

    // FAT has no on-disk anonymous inodes. Preserve the contents only if a
    // live descriptor needs them. Allocate before changing the directory.
    fn preserve(
        &self,
        open: &BTreeMap<u64, OpenFile>,
        path: &str,
        source: Option<u64>,
    ) -> AxResult<Option<(u64, FileHandle)>> {
        let Some(mut meta) = self.metadata(path) else {
            return Ok(None);
        };
        if source == Some(meta.ino) || !open.contains_key(&meta.ino) {
            return Ok(None);
        }
        let size = usize::try_from(meta.size).map_err(|_| AxError::NoMemory)?;
        let bytes = self.read_at(path, 0, size)?;
        if bytes.len() != size {
            return Err(AxError::Io);
        }
        meta.nlink = 0;
        Ok(Some((meta.ino, FileHandle::unlinked_fat(meta, bytes))))
    }

    pub fn chmod(&self, path: &str, mode: u32) -> AxResult {
        if mode & 0o7000 != 0 {
            return Err(LinuxError::EPERM.into());
        }
        if path.is_empty() {
            return Ok(());
        }
        let fs = self.fs.lock();
        let entry = fs.root_dir().entry(path).map_err(as_fs_error)?;
        // Linux FAT ignores changes to permissions the filesystem cannot represent.
        // This mount uses 0755/0644 for directories/files, plus the FAT read-only bit.
        let base = if entry.is_dir() { 0o755 } else { 0o644 };
        let perm = mode & base;
        if !entry.is_dir() && (perm & 0o555) == (base & 0o555) {
            entry
                .set_read_only(perm & 0o222 == 0)
                .map_err(as_fs_error)?;
            fs.sync().map_err(as_fs_error)?;
        }
        Ok(())
    }

    pub fn remove(&self, path: &str) -> AxResult {
        let mut open = self.open.lock();
        let saved = self.preserve(&open, path, None)?;
        let fs = self.fs.lock();
        let root = fs.root_dir();
        let position = root.entry(path).map_err(as_fs_error)?.position();
        root.remove(path).map_err(as_fs_error)?;
        self.inodes.lock().remove(&position);
        if let Some((ino, file)) = saved {
            open.get_mut(&ino).unwrap().location = OpenLocation::Unlinked(file);
        }
        fs.sync().map_err(as_fs_error)
    }

    pub fn rename(&self, old: &str, new: &str, no_replace: bool) -> AxResult {
        let mut open = self.open.lock();
        let source_ino = self.metadata(old).ok_or(AxError::NotFound)?.ino;
        let saved = if no_replace { None } else { self.preserve(&open, new, Some(source_ino))? };
        let fs = self.fs.lock();
        let root = fs.root_dir();
        let source = root.entry(old).map_err(as_fs_error)?;
        let old_pos = source.position();
        let ino = self.inode(old_pos);
        // FAT entries may be reached through either their 8.3 alias or their
        // long name. Compare directory entries rather than textual prefixes.
        let ancestor = |path: &str| {
            path.match_indices('/').find_map(|(end, _)| {
                root.entry(&path[..end])
                    .ok()
                    .filter(|entry| entry.position() == old_pos)
                    .map(|_| end)
            })
        };
        if source.is_dir() && ancestor(new).is_some() {
            return Err(AxError::InvalidInput);
        }
        let mut moved = Vec::new();
        for (&id, state) in open.iter() {
            if let OpenLocation::Linked(path) = &state.location {
                if id == ino {
                    moved.push((id, new.to_string()));
                } else if source.is_dir() {
                    if let Some(end) = ancestor(path) {
                        moved.push((id, alloc::format!("{}{}", new, &path[end..])));
                    }
                }
            }
        }
        let dest_pos = match root.entry(new) {
            Ok(_) if no_replace => return Err(AxError::AlreadyExists),
            Ok(dest) if dest.position() == old_pos => return Ok(()),
            Ok(dest) if dest.is_dir() && !source.is_dir() => return Err(AxError::IsADirectory),
            Ok(dest) if !dest.is_dir() && source.is_dir() => return Err(AxError::NotADirectory),
            Ok(dest) => Some(dest.position()),
            Err(fatfs::Error::NotFound) => None,
            Err(e) => return Err(as_fs_error(e)),
        };
        if no_replace {
            root.rename(old, &root, new).map_err(as_fs_error)?;
        } else {
            root.rename_replace(old, &root, new).map_err(as_fs_error)?;
        }
        let new_pos = root.entry(new).map_err(as_fs_error)?.position();
        let mut inodes = self.inodes.lock();
        inodes.remove(&old_pos);
        if let Some(pos) = dest_pos {
            inodes.remove(&pos);
        }
        inodes.insert(new_pos, ino);
        if let Some((id, file)) = saved {
            open.get_mut(&id).unwrap().location = OpenLocation::Unlinked(file);
        }
        for (id, path) in moved {
            open.get_mut(&id).unwrap().location = OpenLocation::Linked(path);
        }
        fs.sync().map_err(as_fs_error)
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
