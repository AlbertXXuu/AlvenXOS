//! Writable classic ext2 volumes backed by the existing block-device layer.
//! The competition root continues to use the independent read-only EXT4 reader.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use axerrno::{AxError, AxResult, LinuxError};
use axstd::sync::Mutex;
use rsext4::{
    BlockIo, DeviceCapabilities, DeviceGeometry, DirectoryEntryType, Ext4, Ext4Error,
    Ext4ErrorKind, Ext4Result, Ext4Timestamp, FileName, FilePermissions, InodeInfo,
    InodeMetadataUpdate, InodeNumber, MountOptions, MountServices, MutationContext, NoopObserver,
    RenameOptions, SectorId, UnlinkOutcome,
};

use crate::cred::Cred;
use crate::drivers::blockdev::DiskRegion;
use crate::memfs::{
    AttrChange, DirectoryRecord, FileTimes, FsStats, InodeFlags, Meta, TimeUpdate, Timestamp,
};

const SECTOR_SIZE: u64 = 512;

fn fs_error(error: Ext4Error) -> AxError {
    use Ext4ErrorKind::*;
    match error.kind() {
        InvalidInput | InvalidMagic | BadSuperblock => AxError::InvalidInput,
        NotFound => AxError::NotFound,
        AlreadyExists => AxError::AlreadyExists,
        NotDirectory => AxError::NotADirectory,
        IsDirectory => AxError::IsADirectory,
        NotEmpty => AxError::DirectoryNotEmpty,
        NoMemory => AxError::NoMemory,
        ReadOnly => AxError::ReadOnlyFilesystem,
        PermissionDenied => AxError::PermissionDenied,
        UnsupportedFeature | UnsupportedCapability | Unsupported => AxError::OperationNotSupported,
        Busy => LinuxError::EBUSY.into(),
        NoSpace => LinuxError::ENOSPC.into(),
        FileTooLarge => LinuxError::EFBIG.into(),
        Overflow => LinuxError::EOVERFLOW.into(),
        QuotaExceeded => LinuxError::EDQUOT.into(),
        TooManyLinks => LinuxError::EMLINK.into(),
        _ => AxError::Io,
    }
}

struct Device {
    disk: Arc<DiskRegion>,
    readonly: bool,
}

impl BlockIo for Device {
    fn read(&mut self, data: &mut [u8], sector: SectorId, _: u32) -> Ext4Result<()> {
        let offset = sector
            .raw()
            .checked_mul(SECTOR_SIZE)
            .ok_or_else(Ext4Error::overflow)?;
        if self.disk.read_at(offset, data).ok() == Some(data.len()) {
            Ok(())
        } else {
            Err(Ext4Error::io())
        }
    }

    fn write(&mut self, data: &[u8], sector: SectorId, _: u32) -> Ext4Result<()> {
        if self.readonly {
            return Err(Ext4Error::read_only());
        }
        let offset = sector
            .raw()
            .checked_mul(SECTOR_SIZE)
            .ok_or_else(Ext4Error::overflow)?;
        if self.disk.write_fat_at(offset, data).ok() == Some(data.len()) {
            Ok(())
        } else {
            Err(Ext4Error::io())
        }
    }

    fn flush(&mut self) -> Ext4Result<()> {
        self.disk.flush_fat().map_err(|_| Ext4Error::io())
    }

    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(SECTOR_SIZE as u32, self.disk.size_bytes() / SECTOR_SIZE)
    }

    fn capabilities(&self) -> DeviceCapabilities {
        DeviceCapabilities {
            read_only: self.readonly,
            flush: true,
            ..Default::default()
        }
    }
}

struct Clock;

impl rsext4::Clock for Clock {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        Ok(disk_time(crate::memfs::timestamp()))
    }
}

type Mounted = Ext4<Device, rsext4::MountedServices<(), NoopObserver>>;

fn disk_time((seconds, _): Timestamp) -> Ext4Timestamp {
    // Classic ext2 timestamps are stored at second granularity.
    Ext4Timestamp::new(seconds, 0)
}

fn meta(info: InodeInfo) -> Meta {
    Meta {
        mode: info.mode.into(),
        is_dir: info.file_type() == DirectoryEntryType::Directory,
        uid: info.uid,
        gid: info.gid,
        ino: info.number.raw().into(),
        nlink: info.links.into(),
        size: info.size,
        blocks: info.blocks,
        times: FileTimes {
            access: (i64::from(info.atime as i32), 0),
            modify: (i64::from(info.mtime as i32), 0),
            change: (i64::from(info.ctime as i32), 0),
        },
    }
}

struct OpenInode {
    references: usize,
    // Relative to the mount. A removed directory remains pinned without a name.
    directory: Option<String>,
}

struct State {
    fs: Mounted,
    opens: BTreeMap<InodeNumber, OpenInode>,
    orphans: BTreeSet<InodeNumber>,
}

impl State {
    fn lookup(&mut self, path: &str) -> AxResult<InodeInfo> {
        let mut inode = self.fs.inode(self.fs.root_inode()).map_err(fs_error)?;
        for component in path.split('/').filter(|part| !part.is_empty()) {
            let name = FileName::new(component.as_bytes()).map_err(fs_error)?;
            inode = self
                .fs
                .lookup_child(inode.number, name)
                .map_err(fs_error)?
                .ok_or(AxError::NotFound)?;
        }
        Ok(inode)
    }

    fn parent<'a>(&mut self, path: &'a str) -> AxResult<(InodeNumber, FileName<'a>)> {
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
        let name = FileName::new(name.as_bytes()).map_err(fs_error)?;
        Ok((self.lookup(parent)?.number, name))
    }

    fn directory_entries(&mut self, ino: InodeNumber) -> AxResult<Vec<DirectoryRecord>> {
        let mut entries = Vec::new();
        let mut cursor = rsext4::DirectoryCursor::Start;
        while cursor != rsext4::DirectoryCursor::End {
            let page = self.fs.read_directory(ino, cursor, 128).map_err(fs_error)?;
            let Some(last) = page.last() else {
                break;
            };
            cursor = last.next_cursor;
            for entry in page {
                let kind = match entry.file_type {
                    DirectoryEntryType::Unknown => 0,
                    DirectoryEntryType::Fifo => 1,
                    DirectoryEntryType::CharacterDevice => 2,
                    DirectoryEntryType::Directory => 4,
                    DirectoryEntryType::BlockDevice => 6,
                    DirectoryEntryType::RegularFile => 8,
                    DirectoryEntryType::Symlink => 10,
                    DirectoryEntryType::Socket => 12,
                };
                entries.push(DirectoryRecord {
                    name: entry.name,
                    kind,
                    ino: Some(entry.inode.raw().into()),
                });
            }
        }
        Ok(entries)
    }

    fn removed(&mut self, outcome: UnlinkOutcome) -> AxResult {
        if outcome.requires_reap() {
            if let Some(open) = self.opens.get_mut(&outcome.inode) {
                open.directory = None;
            }
            self.orphans.insert(outcome.inode);
            self.reap(outcome.inode)?;
        }
        Ok(())
    }

    fn reap(&mut self, ino: InodeNumber) -> AxResult {
        if !self.opens.contains_key(&ino) && self.orphans.contains(&ino) {
            self.fs.reap_unlinked_inode(ino).map_err(fs_error)?;
            self.orphans.remove(&ino);
        }
        Ok(())
    }
}

pub struct Volume {
    disk: Arc<DiskRegion>,
    readonly: bool,
    state: Mutex<State>,
}

impl Drop for Volume {
    fn drop(&mut self) {
        let _ = self.state.get_mut().fs.unmount();
        self.disk.release_fat_mount();
    }
}

impl Volume {
    pub fn mount(disk: Arc<DiskRegion>, readonly: bool) -> AxResult<Arc<Self>> {
        disk.claim_fat_mount(!readonly)?;
        let result = Self::mount_fs(disk.clone(), readonly);
        match result {
            Ok(fs) => Ok(Arc::new(Self {
                disk,
                readonly,
                state: Mutex::new(State {
                    fs,
                    opens: BTreeMap::new(),
                    orphans: BTreeSet::new(),
                }),
            })),
            Err(error) => {
                disk.release_fat_mount();
                Err(error)
            }
        }
    }

    fn mount_fs(disk: Arc<DiskRegion>, readonly: bool) -> AxResult<Mounted> {
        let mut sb = [0; 1024];
        if disk.read_at(1024, &mut sb)? != sb.len() {
            return Err(AxError::InvalidInput);
        }
        let features = |at| u32::from_le_bytes(sb[at..at + 4].try_into().unwrap());
        const HAS_JOURNAL: u32 = 4;
        const EXTENTS: u32 = 0x40;
        if sb[56..58] != [0x53, 0xef]
            || features(92) & HAS_JOURNAL != 0
            || features(96) & EXTENTS != 0
        {
            return Err(AxError::InvalidInput);
        }
        let options = if readonly {
            MountOptions::read_only_no_journal_replay()
        } else {
            MountOptions::read_write()
        };
        Ext4::mount(
            Device { disk, readonly },
            MountServices::new(Clock, (), NoopObserver),
            options,
        )
        .map_err(fs_error)
    }

    pub fn source(&self) -> &'static str {
        self.disk.path()
    }
    pub fn metadata(&self, path: &str) -> Option<Meta> {
        self.state.lock().lookup(path).ok().map(meta)
    }
    pub fn flags(&self, path: &str) -> AxResult<InodeFlags> {
        self.state
            .lock()
            .lookup(path)
            .map(|info| InodeFlags(info.flags.bits()))
    }

    pub fn sync(&self) -> AxResult {
        self.state.lock().fs.sync().map_err(fs_error)
    }

    pub fn unmount(&self) -> AxResult {
        let mut state = self.state.lock();
        if !state.opens.is_empty() {
            return Err(LinuxError::EBUSY.into());
        }
        while let Some(&ino) = state.orphans.first() {
            state.reap(ino)?;
        }
        state.fs.unmount().map_err(fs_error)
    }

    pub fn stats(&self) -> FsStats {
        let stats = self.state.lock().fs.statfs();
        FsStats {
            magic: 0xef53,
            block_size: stats.block_size,
            blocks: stats.total_blocks,
            free: stats.free_blocks,
            available: stats.free_blocks,
            files: stats.total_inodes.into(),
            free_files: stats.free_inodes.into(),
            readonly: self.readonly,
        }
    }

    pub fn pin(self: &Arc<Self>, path: &str) -> AxResult<(File, Meta)> {
        let mut state = self.state.lock();
        let info = state.lookup(path)?;
        let open = state.opens.entry(info.number).or_insert_with(|| OpenInode {
            references: 0,
            directory: (info.file_type() == DirectoryEntryType::Directory)
                .then(|| String::from(path)),
        });
        open.references += 1;
        Ok((
            File {
                volume: self.clone(),
                ino: info.number,
            },
            meta(info),
        ))
    }

    pub fn create(
        &self,
        path: &str,
        directory: bool,
        exclusive: bool,
        mode: u32,
        uid: u32,
        gid: u32,
    ) -> AxResult {
        let mut state = self.state.lock();
        let (parent, name) = state.parent(path)?;
        if let Some(existing) = state.fs.lookup_child(parent, name).map_err(fs_error)? {
            if exclusive {
                return Err(AxError::AlreadyExists);
            }
            return if directory == (existing.file_type() == DirectoryEntryType::Directory) {
                Ok(())
            } else if directory {
                Err(AxError::NotADirectory)
            } else {
                Err(AxError::IsADirectory)
            };
        }
        let context = MutationContext::new(uid, gid, 0, 0);
        let permissions = FilePermissions::new(mode as u16 & 0o7777).map_err(fs_error)?;
        let result = if directory {
            state
                .fs
                .create_directory(context, parent, name, permissions)
        } else {
            state
                .fs
                .create_regular_file(context, parent, name, permissions)
        };
        result.map(|_| ()).map_err(fs_error)
    }

    pub fn remove(&self, path: &str, directory: bool) -> AxResult {
        let mut state = self.state.lock();
        let (parent, name) = state.parent(path)?;
        let info = state
            .fs
            .lookup_child(parent, name)
            .map_err(fs_error)?
            .ok_or(AxError::NotFound)?;
        InodeFlags(info.flags.bits()).check_write(false)?;
        let outcome = if directory {
            state.fs.remove_empty_directory(parent, name)
        } else {
            state.fs.unlink(parent, name)
        }
        .map_err(fs_error)?;
        state.removed(outcome)
    }

    pub fn rename(&self, old: &str, new: &str, no_replace: bool) -> AxResult {
        let mut state = self.state.lock();
        let (old_parent, old_name) = state.parent(old)?;
        let (new_parent, new_name) = state.parent(new)?;
        let source = state
            .fs
            .lookup_child(old_parent, old_name)
            .map_err(fs_error)?
            .ok_or(AxError::NotFound)?;
        if let Some(target) = state
            .fs
            .lookup_child(new_parent, new_name)
            .map_err(fs_error)?
        {
            if no_replace {
                return Err(AxError::AlreadyExists);
            }
            // The filesystem core reports its metadata type check. Map the
            // conflict to the Linux rename ABI based on the source object.
            let replacing_dir = source.file_type() == DirectoryEntryType::Directory;
            if replacing_dir != (target.file_type() == DirectoryEntryType::Directory) {
                return Err(if replacing_dir {
                    AxError::NotADirectory
                } else {
                    AxError::IsADirectory
                });
            }
        }
        let opts = if no_replace {
            RenameOptions::NO_REPLACE
        } else {
            RenameOptions::REPLACE
        };
        let outcome = state
            .fs
            .rename(old_parent, old_name, new_parent, new_name, opts)
            .map_err(fs_error)?;
        // Hold the same volume lock as rename. In particular, descendant dirfds
        // and cwd follow a renamed ancestor before the old name can be reused.
        for open in state.opens.values_mut() {
            if let Some(path) = &mut open.directory {
                if path == old
                    || path
                        .strip_prefix(old)
                        .is_some_and(|rest| rest.starts_with('/'))
                {
                    path.replace_range(..old.len(), new);
                }
            }
        }
        if let Some(outcome) = outcome.replaced {
            state.removed(outcome)?;
        }
        Ok(())
    }

    pub fn symlink(&self, target: &str, path: &str, uid: u32, gid: u32) -> AxResult {
        let mut state = self.state.lock();
        let (parent, name) = state.parent(path)?;
        state
            .fs
            .create_symlink(
                MutationContext::new(uid, gid, 0, 0),
                parent,
                name,
                target.as_bytes(),
            )
            .map(|_| ())
            .map_err(fs_error)
    }

    pub fn read_link(&self, path: &str) -> Option<String> {
        let mut state = self.state.lock();
        let info = state.lookup(path).ok()?;
        if info.file_type() != DirectoryEntryType::Symlink || info.size > 4096 {
            return None;
        }
        let mut bytes = alloc::vec![0; info.size as usize];
        let size = state.fs.read_inode(info.number, 0, &mut bytes).ok()?;
        bytes.truncate(size);
        String::from_utf8(bytes).ok()
    }

    pub fn link(&self, source: &str, target: &str) -> AxResult {
        let mut state = self.state.lock();
        let inode = state.lookup(source)?.number;
        let (parent, name) = state.parent(target)?;
        state
            .fs
            .hard_link(inode, parent, name)
            .map(|_| ())
            .map_err(fs_error)
    }

    pub fn list_dir(&self, path: &str) -> Option<Vec<(String, bool)>> {
        let mut state = self.state.lock();
        let ino = state.lookup(path).ok()?.number;
        Some(
            state
                .directory_entries(ino)
                .ok()?
                .into_iter()
                .filter(|entry| !matches!(entry.name.as_slice(), b"." | b".."))
                .filter_map(|entry| Some((String::from_utf8(entry.name).ok()?, entry.kind == 4)))
                .collect(),
        )
    }
}

pub struct File {
    volume: Arc<Volume>,
    ino: InodeNumber,
}

impl Drop for File {
    fn drop(&mut self) {
        let mut state = self.volume.state.lock();
        let open = state.opens.get_mut(&self.ino).unwrap();
        open.references -= 1;
        if open.references == 0 {
            state.opens.remove(&self.ino);
            if let Err(error) = state.reap(self.ino) {
                axlog::warn!(
                    "ext2: could not reclaim unlinked inode {}: {:?}",
                    self.ino.raw(),
                    error
                );
            }
        }
    }
}

impl File {
    pub fn directory_path(&self, mount_point: &str) -> AxResult<String> {
        let state = self.volume.state.lock();
        let name = state
            .opens
            .get(&self.ino)
            .and_then(|open| open.directory.as_deref())
            .ok_or(AxError::NotFound)?;
        let mut path = String::from(mount_point);
        if !name.is_empty() {
            path.push('/');
            path.push_str(name);
        }
        Ok(path)
    }

    pub fn directory_entries(&self) -> AxResult<Vec<DirectoryRecord>> {
        let mut state = self.volume.state.lock();
        if state.orphans.contains(&self.ino) {
            return Err(AxError::NotFound);
        }
        state.directory_entries(self.ino)
    }

    pub fn metadata(&self) -> AxResult<Meta> {
        self.volume
            .state
            .lock()
            .fs
            .inode(self.ino)
            .map(meta)
            .map_err(fs_error)
    }
    pub fn flags(&self) -> AxResult<InodeFlags> {
        self.volume
            .state
            .lock()
            .fs
            .inode(self.ino)
            .map(|info| InodeFlags(info.flags.bits()))
            .map_err(fs_error)
    }

    pub fn set_flags(&self, requested: u32, cred: Cred) -> AxResult {
        let mut state = self.volume.state.lock();
        let info = state.fs.inode(self.ino).map_err(fs_error)?;
        const USER_FLAGS: u32 = 0x70;
        let mut flags = InodeFlags(info.flags.bits() & USER_FLAGS);
        flags.set(requested, info.uid, cred)?;
        let flags =
            rsext4::InodeFlags::from_bits_retain((info.flags.bits() & !USER_FLAGS) | flags.0);
        state
            .fs
            .update_inode_metadata(
                self.ino,
                InodeMetadataUpdate {
                    flags: Some(flags),
                    ..Default::default()
                },
            )
            .map(|_| ())
            .map_err(fs_error)
    }

    pub fn set_times(&self, update: &TimeUpdate, cred: &Cred) -> AxResult {
        let mut state = self.volume.state.lock();
        let info = state.fs.inode(self.ino).map_err(fs_error)?;
        update.apply(&mut meta(info), InodeFlags(info.flags.bits()), cred)?;
        state
            .fs
            .update_inode_metadata(
                self.ino,
                InodeMetadataUpdate {
                    atime: update.times[0].map(disk_time),
                    mtime: update.times[1].map(disk_time),
                    ..Default::default()
                },
            )
            .map(|_| ())
            .map_err(fs_error)
    }

    pub fn set_attr(&self, change: AttrChange, cred: &Cred) -> AxResult {
        let mut state = self.volume.state.lock();
        let info = state.fs.inode(self.ino).map_err(fs_error)?;
        InodeFlags(info.flags.bits()).check_write(false)?;
        let mut attrs = meta(info);
        change.apply(&mut attrs, cred)?;
        let permissions = FilePermissions::new(attrs.mode as u16 & 0o7777).map_err(fs_error)?;
        state
            .fs
            .update_inode_metadata(
                self.ino,
                InodeMetadataUpdate {
                    permissions: Some(permissions),
                    owner: Some((attrs.uid, attrs.gid)),
                    ..Default::default()
                },
            )
            .map(|_| ())
            .map_err(fs_error)
    }

    pub fn read(&self, offset: u64, count: usize) -> AxResult<Vec<u8>> {
        let mut state = self.volume.state.lock();
        let info = state.fs.inode(self.ino).map_err(fs_error)?;
        let len = info.size.saturating_sub(offset).min(count as u64) as usize;
        let mut output = Vec::new();
        output
            .try_reserve_exact(len)
            .map_err(|_| AxError::NoMemory)?;
        output.resize(len, 0);
        let copied = state
            .fs
            .read_inode(self.ino, offset, &mut output)
            .map_err(fs_error)?;
        output.truncate(copied);
        Ok(output)
    }

    pub fn write(&self, offset: Option<u64>, data: &[u8], limit: &crate::memfs::FileSizeLimit) -> AxResult<(usize, u64)> {
        let mut state = self.volume.state.lock();
        let info = state.fs.inode(self.ino).map_err(fs_error)?;
        InodeFlags(info.flags.bits()).check_write(offset.is_none())?;
        let offset = offset.unwrap_or(info.size);
        let data = &data[..limit.allowed(offset, data.len())?];
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or(AxError::InvalidInput)?;
        if !data.is_empty() {
            state
                .fs
                .write_inode(self.ino, offset, data)
                .map_err(fs_error)?;
        }
        Ok((data.len(), end))
    }

    pub fn truncate(&self, size: usize, check_growth: impl FnOnce(u64) -> AxResult) -> AxResult {
        let mut state = self.volume.state.lock();
        let info = state.fs.inode(self.ino).map_err(fs_error)?;
        InodeFlags(info.flags.bits()).check_write(false)?;
        check_growth(info.size)?;
        state
            .fs
            .truncate_inode(self.ino, size as u64)
            .map_err(fs_error)
    }
}
