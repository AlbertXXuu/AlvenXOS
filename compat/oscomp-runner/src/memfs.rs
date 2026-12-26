//! Small read/write overlay on top of the read-only ext4 root filesystem.
//!
//! Most oscomp test suites create temporary files in the root filesystem even
//! though the contest image is mounted read-only.  Keep all mutations in a RAM
//! overlay and fall back to ext4 for reads.

extern crate alloc;

use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::string::{String, ToString};
use alloc::sync::{Arc, Weak};
use core::sync::atomic::{AtomicIsize, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use alloc::vec::Vec;
use axerrno::{AxError, AxResult, LinuxError};
use axstd::sync::Mutex;
use axmm::SharedPages;
use core::fmt::Write;
use lazyinit::LazyInit;
use memory_addr::PAGE_SIZE_4K;

/// Disk-backed directory records carry d_ino directly. Synthetic directories
/// resolve the inode number when userspace consumes their snapshot.
#[derive(Debug)]
pub struct DirectoryRecord {
    pub name: Vec<u8>,
    pub kind: u8,
    pub ino: Option<u64>,
}

/// Bound regular-file writes at their actual offset, including atomic append.
pub struct FileSizeLimit {
    pub bytes: u64,
    pub exceeded: core::cell::Cell<bool>,
}

impl FileSizeLimit {
    pub fn new(bytes: u64) -> Self { Self { bytes, exceeded: core::cell::Cell::new(false) } }

    pub fn allowed(&self, offset: u64, count: usize) -> AxResult<usize> {
        if count == 0 || self.bytes == u64::MAX { return Ok(count); }
        if offset >= self.bytes {
            self.exceeded.set(true);
            return Err(LinuxError::EFBIG.into());
        }
        Ok((self.bytes - offset).min(count as u64) as usize)
    }
}

pub type Timestamp = (i64, u32);

pub fn timestamp() -> Timestamp {
    let t = axhal::time::wall_time();
    (t.as_secs() as i64, t.subsec_nanos())
}

#[derive(Debug, Clone, Copy, Default)]
pub struct FileTimes {
    pub access: Timestamp,
    pub modify: Timestamp,
    pub change: Timestamp,
}

impl FileTimes {
    fn created() -> Self {
        let t = timestamp();
        Self { access: t, modify: t, change: t }
    }

    fn set(&mut self, access: Option<Timestamp>, modify: Option<Timestamp>, now: Timestamp) {
        if let Some(t) = access { self.access = t; }
        if let Some(t) = modify { self.modify = t; }
        self.change = now;
    }
}

pub struct TimeUpdate {
    pub times: [Option<Timestamp>; 2],
    pub now: Timestamp,
    pub both_now: bool,
}

impl TimeUpdate {
    pub(crate) fn apply(&self, meta: &mut Meta, flags: InodeFlags, cred: &crate::cred::Cred) -> AxResult {
        flags.check_write(self.both_now)?;
        if cred.fsuid != 0 && cred.fsuid != meta.uid {
            if !self.both_now { return Err(LinuxError::EPERM.into()); }
            if !meta.allows(cred, 2) { return Err(AxError::PermissionDenied); }
        }
        meta.times.set(self.times[0], self.times[1], self.now);
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct Meta {
    pub times: FileTimes,
    pub size: u64,
    pub is_dir: bool,
    pub mode: u32,
    pub ino: u64,
    pub blocks: u64,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u32,
}

impl Meta {
    pub fn check_execute(&self, cred: &crate::cred::Cred) -> AxResult {
        if self.mode & 0o170000 != 0o100000 || self.mode & 0o111 == 0 || !self.allows(cred, 1) {
            return Err(AxError::PermissionDenied);
        }
        Ok(())
    }

    pub fn allows(&self, cred: &crate::cred::Cred, mask: u32) -> bool {
        cred.allows_mode(self.mode, self.uid, self.gid, mask)
    }
}

/// Apply one chmod/chown request while the destination inode is locked.
#[derive(Clone, Copy)]
pub enum AttrChange {
    Mode(u32),
    Ownership { uid: u32, gid: u32 },
}

impl AttrChange {
    pub(crate) fn apply(self, meta: &mut Meta, cred: &crate::cred::Cred) -> AxResult {
        match self {
            Self::Mode(mode) => {
                if cred.fsuid != 0 && cred.fsuid != meta.uid {
                    return Err(LinuxError::EPERM.into());
                }
                let mut permissions = mode & 0o7777;
                if cred.fsuid != 0 && !cred.in_group(meta.gid) {
                    permissions &= !0o2000;
                }
                meta.mode = (meta.mode & !0o7777) | permissions;
            }
            Self::Ownership { uid, gid } => {
                // uid_t and gid_t are 32-bit even on 64-bit syscall ABIs.
                if cred.fsuid != 0 {
                    let owner = cred.fsuid == meta.uid;
                    if uid != u32::MAX && (!owner || uid != meta.uid) {
                        return Err(LinuxError::EPERM.into());
                    }
                    if gid != u32::MAX && (!owner || (gid != meta.gid && !cred.in_group(gid))) {
                        return Err(LinuxError::EPERM.into());
                    }
                }
                if uid != u32::MAX { meta.uid = uid; }
                if gid != u32::MAX { meta.gid = gid; }
                if !meta.is_dir {
                    meta.mode &= !0o4000;
                    if meta.mode & 0o0010 != 0 { meta.mode &= !0o2000; }
                }
            }
        }
        meta.times.change = timestamp();
        Ok(())
    }
}

/// Special files retain their inode identity while unlinked descriptors remain
/// open. An idle named FIFO retains only a weak reference to its old stream.
pub struct SpecialNode {
    pub device: u32,
    pub links: AtomicU32,
    attrs: Mutex<Meta>,
    fifo: Mutex<Weak<crate::process::MemPipe>>,
}

impl SpecialNode {
    fn new(mode: u32, device: u32, uid: u32, gid: u32) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1 << 60);
        Self {
            device,
            links: AtomicU32::new(1),
            attrs: Mutex::new(Meta { times: FileTimes::created(), nlink: 1, size: 0, is_dir: false, mode, uid, gid,
                ino: NEXT.fetch_add(1, Ordering::Relaxed), blocks: 0 }),
            fifo: Mutex::new(Weak::new()),
        }
    }

    pub fn metadata(&self) -> Meta {
        let mut meta = self.attrs.lock().clone();
        meta.nlink = self.links.load(Ordering::Relaxed);
        meta
    }

    pub fn set_times(&self, update: &TimeUpdate, cred: &crate::cred::Cred) -> AxResult {
        update.apply(&mut self.attrs.lock(), InodeFlags::default(), cred)
    }

    pub fn change_attr(&self, change: AttrChange, cred: &crate::cred::Cred) -> AxResult {
        change.apply(&mut self.attrs.lock(), cred)
    }

    pub fn pipe(&self, uid: u32, privileged: bool) -> Arc<crate::process::MemPipe> {
        let mut slot = self.fifo.lock();
        if let Some(pipe) = slot.upgrade() { return pipe; }
        let pipe = Arc::new(crate::process::MemPipe::new_fifo(uid, privileged));
        *slot = Arc::downgrade(&pipe);
        pipe
    }
}

impl core::fmt::Debug for SpecialNode {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SpecialNode").field("ino", &self.attrs.lock().ino).finish()
    }
}

pub enum CreateKind { Regular, Directory, Special { file_type: u32, device: u32 } }

/// Inode flags exposed by the RV64 FS_IOC_GETFLAGS/SETFLAGS ABI.
#[derive(Clone, Copy, Default, Debug)]
pub struct InodeFlags(pub u32);

/// Open directory descriptors keep this instance across rename and unlink.
#[derive(Debug)]
pub struct DirectoryFlags {
    pub flags: InodeFlags,
    pub meta: Meta,
}

impl DirectoryFlags {
    pub fn set_times(&mut self, update: &TimeUpdate, cred: &crate::cred::Cred) -> AxResult {
        update.apply(&mut self.meta, self.flags, cred)
    }

    pub fn change_attr(&mut self, change: AttrChange, cred: &crate::cred::Cred) -> AxResult {
        self.flags.check_write(false)?;
        change.apply(&mut self.meta, cred)
    }
}

impl InodeFlags {
    const IMMUTABLE: u32 = 0x10;
    const APPEND: u32 = 0x20;
    const NODUMP: u32 = 0x40;

    pub fn set(&mut self, requested: u32, owner: u32, cred: crate::cred::Cred) -> AxResult {
        if cred.fsuid != owner && cred.euid != 0 { return Err(LinuxError::EPERM.into()); }
        if requested & !(Self::IMMUTABLE | Self::APPEND | Self::NODUMP) != 0 {
            return Err(AxError::OperationNotSupported);
        }
        // While the immutable bit remains set, even a privileged caller
        // must leave the rest of the inode attributes unchanged.
        if self.0 & requested & Self::IMMUTABLE != 0 && requested != self.0 {
            return Err(LinuxError::EPERM.into());
        }
        if cred.euid != 0 && (requested ^ self.0) & (Self::IMMUTABLE | Self::APPEND) != 0 {
            return Err(LinuxError::EPERM.into());
        }
        self.0 = requested;
        Ok(())
    }

    pub fn check_write(self, append: bool) -> AxResult {
        if self.0 & Self::IMMUTABLE != 0 || self.0 & Self::APPEND != 0 && !append {
            Err(LinuxError::EPERM.into())
        } else { Ok(()) }
    }

    pub fn is_append(self) -> bool { self.0 & Self::APPEND != 0 }
    fn inherited(self) -> Self { Self(self.0 & Self::NODUMP) }
}

enum FileData {
    // A read-only view of unchanged disk data may release its pages at last unmap.
    Ext4(String, Weak<SharedPages>),
    Ext2(crate::ext2::File),
    Ram(Vec<u8>),
    Mapped(Arc<SharedPages>),
}

pub const SEAL_SEAL: u32 = 1;
pub const SEAL_SHRINK: u32 = 2;
pub const SEAL_GROW: u32 = 4;
pub const SEAL_WRITE: u32 = 8;
pub const SEAL_FUTURE_WRITE: u32 = 16;
const WRITE_SEALS: u32 = SEAL_WRITE | SEAL_FUTURE_WRITE;

struct Memfd {
    name: Arc<[u8]>,
    seals: u32,
    writable_maps: usize,
}

pub struct WritableMapping { inode: FileHandle }

impl Drop for WritableMapping {
    fn drop(&mut self) {
        self.inode.0.lock().memfd.as_mut().unwrap().writable_maps -= 1;
    }
}

struct RegularFile {
    memfd: Option<alloc::boxed::Box<Memfd>>,
    leases: crate::file_leases::Leases,
    readers: usize,
    writers: usize,
    executors: usize,
    flags: InodeFlags,
    meta: Meta,
    data: FileData,
}

impl RegularFile {
    fn sealed(&self, bits: u32) -> bool { self.memfd.as_ref().is_some_and(|v| v.seals & bits != 0) }

    fn shared_pages(&mut self, may_write: bool) -> AxResult<Arc<SharedPages>> {
        let pages = match &mut self.data {
            FileData::Mapped(pages) => return Ok(pages.clone()),
            FileData::Ext2(_) => return Err(AxError::OperationNotSupported),
            FileData::Ram(bytes) => Arc::new(SharedPages::from_bytes(core::mem::take(bytes))),
            FileData::Ext4(path, cache) => {
                let pages = match cache.upgrade() {
                    Some(pages) => pages,
                    None => Arc::new(SharedPages::from_bytes(read_ext4(path).ok_or(AxError::NotFound)?)),
                };
                if !may_write {
                    *cache = Arc::downgrade(&pages);
                    return Ok(pages);
                }
                pages
            }
        };
        self.data = FileData::Mapped(pages.clone());
        Ok(pages)
    }

    fn modified(&mut self, size: usize) {
        self.meta.size = size as u64;
        let now = timestamp();
        self.meta.times.set(None, Some(now), now);
    }
}

/// A regular file stays live as long as a directory entry or an open FD
/// refers to it. The link count only counts directory entries.
#[derive(Clone)]
pub struct FileHandle(Arc<Mutex<RegularFile>>);

#[derive(Clone, Copy, Debug)]
pub enum FileUse { Read, Write, Execute }

/// Shared by duplicates, forked processes and any surviving mappings.
#[derive(Debug)]
pub struct FileAccess {
    pub file: FileHandle,
    usage: FileUse,
    pub(crate) lease_signal: AtomicUsize,
}

impl Drop for FileAccess {
    fn drop(&mut self) {
        let mut inode = self.file.0.lock();
        match self.usage {
            FileUse::Read => inode.readers -= 1,
            FileUse::Write => inode.writers -= 1,
            FileUse::Execute => inode.executors -= 1,
        }
        if inode.leases.remove(self as *const Self as usize) { crate::file_leases::wake(); }
    }
}

impl FileAccess {
    pub fn lease_command(self: &Arc<Self>, cmd: usize, arg: usize, fd: usize, pid: usize, fsuid: u32) -> AxResult<isize> {
        use crate::file_leases as lease;
        match cmd {
            lease::GETSIG => return Ok(self.lease_signal.load(Ordering::Acquire) as isize),
            lease::SETSIG if arg <= 64 => {
                let mut inode = self.file.0.lock();
                self.lease_signal.store(arg, Ordering::Release);
                inode.leases.set_signal(Arc::as_ptr(self) as usize, arg);
                return Ok(0);
            }
            lease::SETSIG => return Err(AxError::InvalidInput),
            _ => {}
        }
        let mut inode = self.file.0.lock();
        if cmd == lease::GET { return Ok(inode.leases.get(Arc::as_ptr(self) as usize) as isize); }
        if fsuid != 0 && fsuid != inode.meta.uid { return Err(LinuxError::EACCES.into()); }
        match arg {
            lease::READ if inode.writers != 0 => return Err(AxError::WouldBlock),
            lease::WRITE if inode.readers + inode.writers + inode.executors > 1 => return Err(AxError::WouldBlock),
            lease::READ | lease::WRITE | lease::UNLOCK => {}
            _ => return Err(AxError::InvalidInput),
        }
        inode.leases.set(Arc::as_ptr(self) as usize, self.lease_signal.load(Ordering::Acquire), pid, fd, arg)?;
        Ok(0)
    }
}

impl core::fmt::Debug for FileHandle {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("FileHandle")
    }
}

impl FileHandle {
    pub(crate) fn unlinked_fat(meta: Meta, bytes: Vec<u8>) -> Self { Self::new(meta,FileData::Ram(bytes)) }

    fn new(meta: Meta, data: FileData) -> Self {
        Self(Arc::new(Mutex::new(RegularFile { memfd: None, meta, data, readers: 0, writers: 0, executors: 0, leases: Default::default(), flags: InodeFlags::default() })))
    }

    pub fn memfd(name: Vec<u8>, allow_sealing: bool, cred: &crate::cred::Cred) -> Self {
        let meta = Meta { times: FileTimes::created(), size: 0, blocks: 0, is_dir: false,
            mode: 0o100777, ino: NEXT_RAM_INO.fetch_add(1, Ordering::Relaxed),
            uid: cred.fsuid, gid: cred.fsgid, nlink: 0 };
        let fs = FileSystem::anonymous_shmem();
        let quota = fs.0.as_ref().unwrap().fs.lock().quota.as_ref().unwrap().clone();
        let file = Self::new(meta, FileData::Mapped(Arc::new(SharedPages::with_quota(quota))));
        file.0.lock().memfd = Some(alloc::boxed::Box::new(Memfd { name: Arc::from(name),
            seals: if allow_sealing { 0 } else { SEAL_SEAL }, writable_maps: 0 }));
        file
    }

    pub fn memfd_name(&self) -> Option<Arc<[u8]>> {
        self.0.lock().memfd.as_ref().map(|m| m.name.clone())
    }

    pub fn seals(&self, tmpfs: bool) -> AxResult<u32> {
        self.0.lock().memfd.as_ref().map(|m| m.seals)
            .or_else(|| tmpfs.then_some(SEAL_SEAL)).ok_or(AxError::InvalidInput)
    }

    pub fn add_seals(&self, bits: u32, tmpfs: bool) -> AxResult {
        if bits & !(SEAL_SEAL | SEAL_GROW | SEAL_SHRINK | WRITE_SEALS) != 0 { return Err(AxError::InvalidInput); }
        let mut file = self.0.lock();
        let Some(m) = file.memfd.as_mut() else {
            return Err(if tmpfs { LinuxError::EPERM.into() } else { AxError::InvalidInput });
        };
        if m.seals & SEAL_SEAL != 0 { return Err(LinuxError::EPERM.into()); }
        if bits & SEAL_WRITE != 0 && m.seals & SEAL_WRITE == 0 && m.writable_maps != 0 {
            return Err(LinuxError::EBUSY.into());
        }
        m.seals |= bits;
        Ok(())
    }

    /// Decide VM_MAYWRITE and pin it atomically against F_ADD_SEALS. Splits,
    /// fork and partial unmap share the mapping's lease until the last VMA drops.
    pub fn shared_mapping(&self, mut may_write: bool, requested: bool)
        -> AxResult<(Arc<SharedPages>, bool, Option<WritableMapping>)>
    {
        let mut file = self.0.lock();
        if file.sealed(WRITE_SEALS) {
            if requested { return Err(LinuxError::EPERM.into()); }
            may_write = false;
        }
        let pages = file.shared_pages(may_write)?;
        let lease = file.memfd.as_mut().filter(|_| may_write).map(|m| {
            m.writable_maps += 1;
            WritableMapping { inode: self.clone() }
        });
        Ok((pages, may_write, lease))
    }

    pub fn acquire(&self, usage: FileUse, nonblocking: bool) -> AxResult<Arc<FileAccess>> {
        loop {
            let generation = crate::file_leases::generation();
            let mut inode = self.0.lock();
            if matches!(usage, FileUse::Write) && inode.executors != 0
                || matches!(usage, FileUse::Execute) && inode.writers != 0 {
                return Err(LinuxError::ETXTBSY.into());
            }
            let (blocked, notices) = inode.leases.break_for_open(matches!(usage, FileUse::Write));
            if !blocked {
                match usage {
                    FileUse::Read => inode.readers += 1,
                    FileUse::Write => inode.writers += 1,
                    FileUse::Execute => inode.executors += 1,
                }
                return Ok(Arc::new(FileAccess { file: self.clone(), usage, lease_signal: AtomicUsize::new(0) }));
            }
            drop(inode);
            for notice in notices { notice.send(); }
            if nonblocking { return Err(AxError::WouldBlock); }
            crate::file_leases::wait(generation)?;
        }
    }

    pub fn flags(&self) -> InodeFlags {
        let file = self.0.lock();
        if let FileData::Ext2(disk) = &file.data {
            return disk.flags().unwrap_or_default();
        }
        file.flags
    }

    pub fn ext2_directory_entries(&self) -> Option<AxResult<Vec<DirectoryRecord>>> {
        match &self.0.lock().data {
            FileData::Ext2(disk) => Some(disk.directory_entries()),
            _ => None,
        }
    }

    pub fn set_flags(&self, requested: u32, cred: crate::cred::Cred) -> AxResult {
        let mut inode = self.0.lock();
        if let FileData::Ext2(disk) = &inode.data { return disk.set_flags(requested, cred); }
        let owner = inode.meta.uid;
        inode.flags.set(requested, owner, cred)
    }

    pub fn check_attr_change(&self) -> AxResult { self.flags().check_write(false) }

    pub fn set_times(&self, update: &TimeUpdate, cred: &crate::cred::Cred) -> AxResult {
        let mut file = self.0.lock();
        if let FileData::Ext2(disk) = &file.data { return disk.set_times(update, cred); }
        let flags = file.flags;
        update.apply(&mut file.meta, flags, cred)
    }

    pub fn advise(&self, offset: u64, len: u64, advice: u32) {
        let file = self.0.lock();
        if let FileData::Ext4(path, _) = &file.data {
            crate::myfs::advise_root_file(path, file.meta.size, offset, len, advice);
        }
    }

    pub fn identity(&self) -> usize { Arc::as_ptr(&self.0) as usize }

    fn same_file(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    pub fn metadata(&self) -> Meta {
        let file = self.0.lock();
        let mut meta = file.meta.clone();
        match &file.data {
            FileData::Mapped(pages) => meta.blocks = pages.file_blocks(),
            FileData::Ram(data) => meta.blocks = data.len().div_ceil(PAGE_SIZE_4K) as u64 * (PAGE_SIZE_4K / 512) as u64,
            FileData::Ext4(_, _) => {}
            FileData::Ext2(disk) => return disk.metadata().unwrap_or(meta),
        }
        meta
    }

    fn copy_bytes(bytes: &[u8]) -> AxResult<Vec<u8>> {
        let mut copy = Vec::new();
        copy.try_reserve_exact(bytes.len()).map_err(|_| AxError::NoMemory)?;
        copy.extend_from_slice(bytes);
        Ok(copy)
    }

    pub fn read_all(&self) -> Option<Vec<u8>> {
        match &self.0.lock().data {
            FileData::Mapped(pages) => pages.file_bytes(0, usize::MAX).ok(),
            FileData::Ext4(path, _) => read_ext4(path),
            FileData::Ext2(disk) => disk.read(0, usize::MAX).ok(),
            FileData::Ram(data) => Self::copy_bytes(data).ok(),
        }
    }

    pub fn read_at(&self, offset: u64, count: usize) -> AxResult<Vec<u8>> {
        let file = self.0.lock();
        match &file.data {
            FileData::Ext2(disk) => disk.read(offset, count),
            FileData::Mapped(pages) => Ok(pages.file_bytes(usize::try_from(offset).unwrap_or(usize::MAX), count)?),
            FileData::Ext4(path, _) => {
                use axstd::io::{Read, Seek, SeekFrom};

                let remaining = file.meta.size.saturating_sub(offset);
                let len = count.min(usize::try_from(remaining).unwrap_or(usize::MAX));
                let mut bytes = Vec::new();
                if len == 0 {
                    return Ok(bytes);
                }
                bytes.try_reserve_exact(len).map_err(|_| AxError::NoMemory)?;
                bytes.resize(len, 0);
                let mut source = axstd::fs::File::open(path)?;
                source.seek(SeekFrom::Start(offset))?;
                let read = source.read(&mut bytes)?;
                bytes.truncate(read);
                Ok(bytes)
            }
            FileData::Ram(data) => Self::copy_bytes(read_range(data, offset, count)),
        }
    }

    #[cfg(target_arch = "riscv64")]
    pub fn read_memory_at(&self, offset: u64, output: &mut [u8]) -> Option<usize> {
        let file = self.0.lock();
        match &file.data {
            FileData::Mapped(pages) => {
                let start = usize::try_from(offset).unwrap_or(usize::MAX);
                Some(pages.read_file_into(start, output))
            }
            FileData::Ram(data) => {
                let bytes = read_range(data, offset, output.len());
                output[..bytes.len()].copy_from_slice(bytes);
                Some(bytes.len())
            }
            FileData::Ext2(_) | FileData::Ext4(_, _) => None,
        }
    }

    pub fn write_at(&self, offset: Option<u64>, bytes: &[u8], limit: &FileSizeLimit) -> AxResult<(usize, u64)> {
        let mut file = self.0.lock();
        if file.executors != 0 { return Err(LinuxError::ETXTBSY.into()); }
        if let FileData::Ext2(disk) = &file.data { return disk.write(offset, bytes, limit); }
        file.flags.check_write(offset.is_none())?;
        let offset = offset.unwrap_or(file.meta.size);
        let bytes = &bytes[..limit.allowed(offset, bytes.len())?];
        let start = usize::try_from(offset).map_err(|_| AxError::InvalidInput)?;
        if bytes.is_empty() {
            return Ok((0, offset));
        }
        let end = start
            .checked_add(bytes.len())
            .ok_or(AxError::InvalidInput)?;
        if file.sealed(WRITE_SEALS) || file.sealed(SEAL_GROW) && end as u64 > file.meta.size {
            return Err(LinuxError::EPERM.into());
        }
        // Keep tiny overlay files in-line. A large or sparse write promotes the
        // inode to the same page store that backs its shared mappings.
        let (written, size) = match &mut file.data {
            FileData::Ram(data) if end <= PAGE_SIZE_4K => {
                if end > data.len() {
                    data.try_reserve(end - data.len()).map_err(|_| AxError::NoMemory)?;
                    data.resize(end, 0);
                }
                data[start..end].copy_from_slice(bytes);
                (bytes.len(), data.len())
            }
            _ => file.shared_pages(true)?.write_file(start, bytes)?,
        };
        file.modified(size);
        Ok((written, offset + written as u64))
    }

    pub fn punch_memfd(&self, start: usize, end: usize) -> AxResult {
        let pages = {
            let mut file = self.0.lock();
            if file.memfd.is_none() { return Err(AxError::OperationNotSupported); }
            if file.sealed(WRITE_SEALS) { return Err(LinuxError::EPERM.into()); }
            file.shared_pages(true)?
        };
        if !crate::shared_file_maps::fence_available() { return Err(AxError::OperationNotSupported); }
        // Never hold the inode while taking address-space locks. mmap takes
        // these locks when splitting and dropping file-backed areas.
        crate::shared_file_maps::evict(&pages, start, end)?;
        let mut file = self.0.lock();
        if file.sealed(WRITE_SEALS) { return Err(LinuxError::EPERM.into()); }
        if file.executors != 0 { return Err(LinuxError::ETXTBSY.into()); }
        file.flags.check_write(false)?;
        pages.punch_shmem(start, end);
        let size = file.meta.size as usize;
        file.modified(size);
        Ok(())
    }

    pub fn allocate_range(&self, start: usize, end: usize, keep_size: bool,
                          check_growth: impl FnOnce(u64) -> AxResult) -> AxResult {
        let mut file = self.0.lock();
        if file.executors != 0 { return Err(LinuxError::ETXTBSY.into()); }
        file.flags.check_write(true)?;
        let old_size = file.meta.size;
        if file.sealed(SEAL_GROW) && end as u64 > old_size { return Err(LinuxError::EPERM.into()); }
        check_growth(old_size)?;
        let size = file.shared_pages(true)?.preallocate_file(start, end, keep_size)?;
        if size as u64 != old_size { file.modified(size); }
        else { file.meta.times.change = timestamp(); }
        Ok(())
    }

    pub fn truncate_checked(&self, len: usize, check_growth: impl FnOnce(u64) -> AxResult) -> AxResult {
        let mut file = self.0.lock();
        if file.executors != 0 { return Err(LinuxError::ETXTBSY.into()); }
        file.flags.check_write(false)?;
        if let FileData::Ext2(disk) = &file.data { return disk.truncate(len, check_growth); }
        if len as u64 > file.meta.size && file.sealed(SEAL_GROW)
            || (len as u64) < file.meta.size && file.sealed(SEAL_SHRINK) { return Err(LinuxError::EPERM.into()); }
        check_growth(file.meta.size)?;
        if file.meta.size == len as u64 {
            return Ok(());
        }
        let mut invalidate = None;
        match &mut file.data {
            FileData::Ram(data) if len <= data.len() => {
                data.truncate(len);
                if len <= data.capacity() / 2 { data.shrink_to_fit(); }
            }
            FileData::Ext4(_, cache) if len == 0 && cache.upgrade().is_none() => {
                file.data = FileData::Ram(Vec::new());
            }
            _ => {
                let pages = file.shared_pages(true)?;
                if pages.resize_file(len, crate::shared_file_maps::fence_available)? {
                    invalidate = Some(pages);
                }
            }
        }
        file.modified(len);
        drop(file);
        if let Some(pages) = invalidate {
            crate::shared_file_maps::invalidate(&pages, len)?;
        }
        Ok(())
    }

    pub fn change_attr(&self, change: AttrChange, cred: &crate::cred::Cred) -> AxResult {
        let mut file = self.0.lock();
        file.flags.check_write(false)?;
        if let FileData::Ext2(disk) = &file.data { return disk.set_attr(change, cred); }
        change.apply(&mut file.meta, cred)
    }

}

static NEXT_RAM_INO: AtomicU64 = AtomicU64::new(1 << 63);

struct MemFs {
    quota: Option<Arc<axmm::PageQuota>>,
    // A modified original inode can have other on-disk names that the guest
    // has never opened. Keep it reachable until its final link is removed.
    disk_hardlinks: BTreeMap<u64, FileHandle>,
    dir_flags: BTreeMap<String, Arc<Mutex<DirectoryFlags>>>,
    path_times: BTreeMap<String, FileTimes>,
    special: BTreeMap<String, Arc<SpecialNode>>,
    files: BTreeMap<String, FileHandle>,
    dirs: BTreeSet<String>,
    /// Symbolic links created at runtime: link path -> target.
    symlinks: BTreeMap<String, String>,
    /// Permission bits changed through chmod.
    modes: BTreeMap<String, u32>,
    /// Owner/group changed through chown.
    owners: BTreeMap<String, (u32, u32)>,
    /// Paths from ext4 that were unlinked in the overlay.
    removed: BTreeSet<String>,
}

impl MemFs {
    fn has_entry(&self, path: &str) -> bool {
        self.dirs.contains(path) || self.files.contains_key(path)
            || self.special.contains_key(path) || self.symlinks.contains_key(path)
    }

    fn drop_link(&mut self, file: &FileHandle) {
        let mut inode = file.0.lock();
        inode.meta.nlink -= 1;
        if inode.meta.nlink == 0 {
            self.disk_hardlinks.remove(&inode.meta.ino);
        }
    }

    fn flags(&self, path: &str) -> InodeFlags {
        if let Some(file) = self.files.get(path) { return file.flags(); }
        self.dir_flags.get(path).map(|value| value.lock().flags).unwrap_or_default()
    }
    fn new_file_data(&self, data: Vec<u8>) -> AxResult<FileData> {
        let Some(quota) = &self.quota else { return Ok(FileData::Ram(data)); };
        let pages = SharedPages::with_quota(quota.clone());
        if !data.is_empty() && pages.write_file(0, &data)?.0 != data.len() {
            return Err(AxError::StorageFull);
        }
        Ok(FileData::Mapped(Arc::new(pages)))
    }

    fn install_regular(&mut self, path: &str, data: Vec<u8>, mode: u32, uid: u32, gid: u32) -> AxResult {
        let size = data.len() as u64;
        let meta = Meta { times: FileTimes::created(), size, blocks: size.div_ceil(512), is_dir: false,
            mode: 0o100000 | (mode & 0o7777), ino: NEXT_RAM_INO.fetch_add(1, Ordering::Relaxed),
            uid, gid, nlink: 1 };
        let file = FileHandle::new(meta, self.new_file_data(data)?);
        file.0.lock().flags = self.flags(parent_of(path)).inherited();
        self.files.insert(path.into(), file);
        Ok(())
    }

    fn new(dirs: BTreeSet<String>) -> Self {
        Self {
            quota: None,
            disk_hardlinks: BTreeMap::new(),
            path_times: BTreeMap::new(),
            files: BTreeMap::new(),
            special: BTreeMap::new(),
            dirs,
            dir_flags: BTreeMap::new(),
            symlinks: BTreeMap::new(),
            modes: BTreeMap::new(),
            owners: BTreeMap::new(),
            removed: BTreeSet::new(),
        }
    }
}

static NEXT_ANON_MINOR: AtomicU32 = AtomicU32::new(3);
static MEMFS: LazyInit<Mutex<MemFs>> = LazyInit::new();
static MOUNTS: Mutex<BTreeMap<String, Arc<Mount>>> = Mutex::new(BTreeMap::new());

/// Flush all mounted filesystems without holding the mount table over I/O.
pub fn sync_mounts() {
    let mounts = {
        let table = MOUNTS.lock();
        let mut mounts = Vec::new();
        if mounts.try_reserve_exact(table.len()).is_err() {
            axlog::warn!("not enough memory to snapshot mounts for sync");
            return;
        }
        mounts.extend(table.values().cloned());
        mounts
    };
    for mount in mounts {
        if let Err(error) = FileSystem(Some(mount)).sync() {
            axlog::warn!("filesystem sync failed: {:?}", error);
        }
    }
}

static ROOT_ATTR_LOCK: Mutex<()> = Mutex::new(());

struct Mount {
    minor: u32,
    attr_lock: Mutex<()>,
    path: String,
    fs: Mutex<MemFs>,
    kind: &'static str,
    // A negative value makes the mount read-only; other values count writable opens.
    writers: Arc<AtomicIsize>,
    vfat: Option<crate::vfat::Volume>,
    ext2: Option<Arc<crate::ext2::Volume>>,
    ext2_inodes: Mutex<BTreeMap<u64, Weak<Mutex<RegularFile>>>>,
}

#[derive(Debug)]
pub struct MountWriter(Arc<AtomicIsize>);

impl Drop for MountWriter {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// The filesystem selected at open time. A mounted filesystem stays busy
/// while any open descriptor or filesystem operation holds this reference.
#[derive(Clone, Default)]
pub struct FileSystem(Option<Arc<Mount>>);

impl core::fmt::Debug for FileSystem {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self.0.as_deref() {
            Some(mount) => f.debug_tuple("Mounted").field(&mount.path).finish(),
            None => f.write_str("RootFileSystem"),
        }
    }
}

fn under(path: &str, directory: &str) -> bool {
    path == directory || path.strip_prefix(directory).is_some_and(|rest| rest.starts_with('/'))
}

pub fn filesystem(path: &str) -> FileSystem {
    let mounts = MOUNTS.lock();
    FileSystem(
        mounts
            .iter()
            .find(|(point, _)| under(path, point))
            .map(|(_, mount)| Arc::clone(mount)),
    )
}

pub fn mount_memory(target: &str, kind: &'static str, readonly: bool, limit: Option<usize>) -> AxResult {
    insert_mount(target, kind, readonly, None, None, limit)
}

pub fn mount_vfat(target: &str, volume: crate::vfat::Volume) -> AxResult {
    insert_mount(target, "vfat", !volume.writable(), Some(volume), None, None)
}

pub fn mount_ext2(target: &str, volume: Arc<crate::ext2::Volume>, readonly: bool) -> AxResult {
    insert_mount(target, "ext2", readonly, None, Some(volume), None)
}

fn insert_mount(target: &str, kind: &'static str, readonly: bool, vfat: Option<crate::vfat::Volume>,
    ext2: Option<Arc<crate::ext2::Volume>>, limit: Option<usize>) -> AxResult {
    if target == "/" || ["/proc", "/dev", "/sys"].iter().any(|path| under(target, path)) {
        return Err(AxError::from(LinuxError::EBUSY));
    }
    let mut mounts = MOUNTS.lock();
    if mounts.keys().any(|path| under(target, path) || under(path, target)) {
        return Err(AxError::from(LinuxError::EBUSY));
    }
    let meta = FileSystem::default().metadata(target).ok_or(AxError::NotFound)?;
    if !meta.is_dir {
        return Err(AxError::NotADirectory);
    }
    let dirs = BTreeSet::from([target.to_string()]);
    let mut fs = MemFs::new(dirs);
    if kind == "tmpfs" {
        fs.modes.insert(target.into(), 0o1777);
        let pages = limit.unwrap_or_else(|| axalloc::global_allocator().managed_memory().0 / (2 * PAGE_SIZE_4K));
        fs.quota = Some(Arc::new(axmm::PageQuota::new(pages)));
    }

    mounts.insert(
        target.to_string(),
        Arc::new(Mount {
            minor: NEXT_ANON_MINOR.fetch_add(1, Ordering::Relaxed),
            attr_lock: Mutex::new(()),
            path: target.to_string(),
            fs: Mutex::new(fs),
            kind,
            writers: Arc::new(AtomicIsize::new(if readonly { -1 } else { 0 })),
            vfat,
            ext2,
            ext2_inodes: Mutex::new(BTreeMap::new()),
        }),
    );
    Ok(())
}

pub fn remount_memory(target: &str, readonly: bool, limit: Option<usize>) -> AxResult {
    let mounts = MOUNTS.lock();
    let mount = mounts.get(target).ok_or(AxError::InvalidInput)?;
    if mount.vfat.is_some() || mount.ext2.is_some() { return Err(LinuxError::EOPNOTSUPP.into()); }
    let change_mode = || -> AxResult {
        if readonly {
            if matches!(mount.writers.compare_exchange(0, -1, Ordering::AcqRel, Ordering::Acquire), Err(n) if n > 0) {
                return Err(LinuxError::EBUSY.into());
            }
        } else {
            let _ = mount.writers.compare_exchange(-1, 0, Ordering::AcqRel, Ordering::Acquire);
        }
        Ok(())
    };
    if let Some(limit) = limit {
        let quota = mount.fs.lock().quota.clone().ok_or(AxError::InvalidInput)?;
        quota.resize(limit, change_mode)
    } else { change_mode() }
}

pub fn unmount(target: &str) -> AxResult {
    let mut mounts = MOUNTS.lock();
    let mount = mounts.get(target).ok_or(AxError::InvalidInput)?;
    if Arc::strong_count(mount) != 1 {
        return Err(AxError::from(LinuxError::EBUSY));
    }
    if let Some(volume) = &mount.vfat {
        volume.prepare_unmount()?;
    }
    if let Some(volume) = &mount.ext2 { volume.unmount()?; }
    mounts.remove(target);
    Ok(())
}

/// Linux asm-generic filesystem statistics. Counts use filesystem blocks.
#[derive(Default)]
pub struct FsStats {
    pub magic: u64,
    pub block_size: u64,
    pub blocks: u64,
    pub free: u64,
    pub available: u64,
    pub files: u64,
    pub free_files: u64,
    pub readonly: bool,
}

fn append_mount_field(out: &mut String, field: &str) {
    for ch in field.chars() {
        match ch {
            ' ' => out.push_str("\\040"),
            '\t' => out.push_str("\\011"),
            '\n' => out.push_str("\\012"),
            '\\' => out.push_str("\\134"),
            _ => out.push(ch),
        }
    }
}

fn append_mount(out: &mut String, source: &str, target: &str, kind: &str, options: &str) {
    append_mount_field(out, source);
    out.push(' ');
    append_mount_field(out, target);
    writeln!(out, " {kind} {options} 0 0").unwrap();
}

/// Render the root backing filesystem and live VFS mounts in mtab format.
pub fn mount_table() -> String {
    let (source, kind, options) = crate::myfs::root_mount();
    let mut out = String::new();
    append_mount(&mut out, source, "/", kind, options);
    for mount in MOUNTS.lock().values() {
        let (source, kind, options) = match &mount.vfat {
            Some(volume) => (volume.source(), "vfat", if volume.writable() { "rw" } else { "ro" }),
            None if mount.ext2.is_some() => (mount.ext2.as_ref().unwrap().source(), "ext2",
                if mount.writers.load(Ordering::Acquire) < 0 { "ro" } else { "rw" }),
            // Both memory mount names use the same in-RAM filesystem backend.
            None => ("none", mount.kind, if mount.writers.load(Ordering::Acquire) < 0 { "ro" } else { "rw" }),
        };
        append_mount(&mut out, source, &mount.path, kind, options);
    }
    out
}

pub fn mount_covers_path(path: &str) -> bool {
    MOUNTS.lock().keys().any(|point| under(point, path))
}

/// Supply the RV64 userland loader missing from the competition root, without
/// replacing a loader supplied by the mounted operating-system image.
#[cfg(target_arch = "riscv64")]
pub fn install_musl_loaders() {
    use axstd::io::Read;

    const HARD: &str = "/lib/ld-musl-riscv64.so.1";
    const SOFT: &str = "/lib/ld-musl-riscv64-sf.so.1";
    const DISK_LIBC: &str = "/musl/lib/libc.so";
    let mut ehdr = [0u8; 64];
    let disk_abi = axstd::fs::File::open(DISK_LIBC).ok().and_then(|mut file| {
        file.read_exact(&mut ehdr).ok()?;
        // ELF64, little-endian, ET_DYN, EM_RISCV, EF_RISCV_FLOAT_ABI.
        if ehdr.starts_with(b"\x7fELF\x02\x01") && ehdr[16..20] == [3, 0, 243, 0] {
            Some(ehdr[48] & 6)
        } else {
            None
        }
    });
    let mut root = root_fs().lock();
    for (path, flags) in [(HARD, 4), (SOFT, 0)] {
        if axstd::fs::metadata(path).is_ok() {
            continue;
        }
        let name = path.trim_start_matches("/lib/");
        if let Some(target) = ["/musl/lib", "/usr/lib", "/lib64"].iter()
            .map(|dir| alloc::format!("{dir}/{name}"))
            .find(|candidate| axstd::fs::metadata(candidate).is_ok())
        {
            root.symlinks.insert(path.into(), target);
        } else if disk_abi == Some(flags) {
            root.symlinks.insert(path.into(), DISK_LIBC.into());
        } else if path == HARD {
            let loader = include_bytes!(concat!(env!("OUT_DIR"), "/ld-musl-riscv64.so.1"));
            root.install_regular(path, loader.to_vec(), 0o755, 0, 0).expect("initial ramfs is unbounded");
        }
    }
}

/// Make the original RV64 glibc runtime visible to its own loader even when
/// an exec supplies an empty environment. Keep any preinstalled runtime.
#[cfg(target_arch = "riscv64")]
pub fn install_glibc_runtime_links() {
    const DIR: &str = "/usr/lib/riscv64-linux-gnu";
    if axstd::fs::metadata(DIR).is_ok_and(|meta| !meta.is_dir()) { return; }
    let Ok(entries) = axstd::fs::read_dir("/glibc/lib") else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.contains(".so.") { continue; }
        let path = alloc::format!("{DIR}/{name}");
        let target = alloc::format!("/glibc/lib/{name}");
        let fs = filesystem(&path);
        if !fs.exists(&path) && fs.symlink_metadata(&path).is_none() && axstd::fs::metadata(&target).is_ok() {
            let mut root = root_fs().lock();
            root.dirs.insert(DIR.into());
            root.symlinks.insert(path, target);
        }
    }
}

#[cfg(rv64_glibc_unwinder)]
pub fn install_glibc_unwinder() {
    const DIR: &str = "/usr/lib/riscv64-linux-gnu";
    const PATH: &str = "/usr/lib/riscv64-linux-gnu/libgcc_s.so.1";
    if ["/glibc/lib/libgcc_s.so.1", "/lib/riscv64-linux-gnu/libgcc_s.so.1",
        PATH, "/lib/libgcc_s.so.1", "/usr/lib/libgcc_s.so.1"].iter()
        .any(|path| axstd::fs::metadata(path).is_ok()) {
        return;
    }
    if axstd::fs::metadata(DIR).is_ok_and(|meta| !meta.is_dir()) {
        return;
    }
    let mut root = root_fs().lock();
    root.dirs.insert(DIR.into());
    let unwind = include_bytes!(concat!(env!("OUT_DIR"), "/libgcc_s.so.1"));
    root.install_regular(PATH, unwind.to_vec(), 0o755, 0, 0).expect("initial ramfs is unbounded");
}

/// Install glibc's standard UTF-8 locale on a minimal guest root image.
#[cfg(target_arch = "riscv64")]
pub fn install_glibc_locale() {
    const PREFIX: &str = "/usr/lib/locale";
    if axstd::fs::metadata("/glibc/lib/libc.so.6").is_err()
        || axstd::fs::metadata("/usr/lib/locale/locale-archive").is_ok()
        || ["/usr/lib/locale/C.utf8", "/usr/lib/locale/C.UTF-8"].iter().any(|path| {
            axstd::fs::read_dir(path).is_ok() || axstd::fs::metadata(path).is_ok()
        })
    {
        return;
    }
    let prefix_on_disk = axstd::fs::read_dir(PREFIX).is_ok();
    if !prefix_on_disk && !matches!(axstd::fs::metadata(PREFIX), Err(axstd::io::Error::NotFound)) {
        return;
    }
    macro_rules! categories {
        ($($name:literal),* $(,)?) => { &[$((
            concat!("/usr/lib/locale/C.utf8/", $name),
            include_bytes!(concat!("../../vendor/glibc-locale/C.utf8/", $name)).as_slice(),
        )),*] };
    }
    let mut root = root_fs().lock();
    if !prefix_on_disk {
        root.dirs.insert(PREFIX.into());
    }
    for path in ["/usr/lib/locale/C.utf8", "/usr/lib/locale/C.utf8/LC_MESSAGES"] {
        root.dirs.insert(path.into());
    }
    for &(path, data) in categories!(
        "LC_CTYPE", "LC_COLLATE", "LC_TIME", "LC_NUMERIC", "LC_MONETARY",
        "LC_MESSAGES/SYS_LC_MESSAGES", "LC_PAPER", "LC_NAME", "LC_ADDRESS",
        "LC_TELEPHONE", "LC_MEASUREMENT", "LC_IDENTIFICATION",
    ) {
        root.install_regular(path, data.to_vec(), 0o644, 0, 0).expect("initial ramfs is unbounded");
    }
}

fn root_fs() -> &'static Mutex<MemFs> {
    if !MEMFS.is_inited() {
        let mut dirs = BTreeSet::new();
        for d in [
            "/", "/tmp", "/var", "/var/tmp", "/dev", "/proc", "/sys", "/etc",
            "/boot", "/bin", "/sbin", "/lib", "/usr", "/usr/bin", "/usr/lib", "/home",
            // The oscomp `openat` test opens "./mnt" as a directory before
            // creating a file inside it; the contest image has no /mnt.
            "/mnt",
        ] {
            dirs.insert(String::from(d));
        }
        let mut fs = MemFs::new(dirs);
        let config = alloc::format!("/boot/config-{}", crate::config::KERNEL_RELEASE);
        fs.install_regular(&config, crate::config::abi_config().into_bytes(), 0o444, 0, 0).expect("initial ramfs is unbounded");
        // POSIX shared-memory objects live in a writable, shared directory.
        if matches!(axstd::fs::metadata("/dev/shm"), Err(axstd::io::Error::NotFound)) {
            fs.dirs.insert("/dev/shm".into());
            fs.modes.insert("/dev/shm".into(), 0o1777);
        }
        MEMFS.init_once(Mutex::new(fs));
    }
    &MEMFS
}

pub fn init() {
    let _ = root_fs();
}

fn hash_path(path: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in path.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn normalize(base: &str, path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for p in base.split('/').chain(path.split('/')) {
        match p {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            _ => parts.push(p),
        }
    }
    if parts.is_empty() {
        String::from("/")
    } else {
        let mut s = String::new();
        for p in parts {
            s.push('/');
            s.push_str(p);
        }
        s
    }
}

/// A resolved name paired with the filesystem that owns it.
#[derive(Clone)]
pub struct ResolvedPath {
    pub name: String,
    pub file_system: FileSystem,
}

impl ResolvedPath {
    pub fn at_root(name: &str) -> Self {
        let name = normalize("/", name);
        let file_system = filesystem(&name);
        Self { name, file_system }
    }
}

/// A directory held by cwd, a process root or a directory descriptor.
#[derive(Clone)]
pub struct DirectoryRef {
    path: ResolvedPath,
    inode: Option<DirectoryInode>,
}

#[derive(Clone)]
enum DirectoryInode {
    Ext2(FileHandle),
    Overlay(Arc<Mutex<DirectoryFlags>>),
}

impl DirectoryRef {
    pub fn pin(path: ResolvedPath) -> Self {
        let fs = &path.file_system;
        let inode = if fs.ext2_path(&path).is_some() {
            fs.pin_ext2(&path).map(DirectoryInode::Ext2)
        } else if path.name != "/" {
            fs.directory_flags(&path).map(DirectoryInode::Overlay)
        } else {
            None
        };
        Self { path, inode }
    }

    pub fn from_fd(entry: &crate::process::FdEntry) -> AxResult<Self> {
        if !matches!(entry.kind, crate::process::FdKind::Dir) { return Err(AxError::NotADirectory); }
        let inode = if entry.file_system.ext2_path(&entry.path).is_some() {
            Some(DirectoryInode::Ext2(entry.file.clone().ok_or(AxError::NotFound)?))
        } else {
            entry.directory_flags.clone().map(DirectoryInode::Overlay)
        };
        Ok(Self {
            path: ResolvedPath { name: entry.path.clone(), file_system: entry.file_system.clone() },
            inode,
        })
    }

    pub fn pinned_metadata(&self) -> Option<Meta> {
        match self.inode.as_ref()? {
            DirectoryInode::Ext2(file) => Some(file.metadata()),
            DirectoryInode::Overlay(dir) => Some(dir.lock().meta.clone()),
        }
    }

    pub fn resolved(&self) -> AxResult<ResolvedPath> {
        let fs = &self.path.file_system;
        let name = match &self.inode {
            Some(DirectoryInode::Ext2(file)) => {
                let inode = file.0.lock();
                let FileData::Ext2(disk) = &inode.data else { return Err(AxError::Io); };
                disk.directory_path(&fs.0.as_ref().ok_or(AxError::Io)?.path)?
            }
            Some(DirectoryInode::Overlay(dir)) => fs.open_dir_path(&self.path, dir).ok_or(AxError::NotFound)?,
            None if fs.ext2_path(&self.path).is_some() => return Err(AxError::NotFound),
            None => return Ok(self.path.clone()),
        };
        Ok(ResolvedPath { name, file_system: fs.clone() })
    }
}

#[derive(Clone)]
pub struct FsContext {
    pub root: DirectoryRef,
    pub cwd: DirectoryRef,
    pub umask: usize,
}

impl FsContext {
    pub fn new(cwd: &str) -> Self {
        Self {
            root: DirectoryRef::pin(ResolvedPath::at_root("/")),
            cwd: DirectoryRef::pin(ResolvedPath::at_root(cwd)),
            umask: 0o022,
        }
    }
}

impl core::ops::Deref for ResolvedPath {
    type Target = str;

    fn deref(&self) -> &str {
        &self.name
    }
}

fn visible_filesystem(path: &str, covered: Option<&str>) -> FileSystem {
    if covered.is_some_and(|point| under(path, point)) {
        FileSystem::default()
    } else {
        filesystem(path)
    }
}

/// Walk each component in order. In particular, a symlink can change the
/// parent of a following "..", and a trailing slash requires a directory.
pub fn resolve_from(
    root: &ResolvedPath,
    base: &ResolvedPath,
    path: &str,
    follow_final: bool,
    mut search_directory: impl FnMut(&FileSystem, &str) -> AxResult,
) -> AxResult<ResolvedPath> {
    let absolute = path.starts_with('/');
    let covered_mount = |dir: &ResolvedPath| {
        if dir.file_system.0.is_none() && dir.name != "/" { filesystem(dir).0 } else { None }
    };
    let root_cover = covered_mount(root);
    let base_cover = if absolute { None } else { covered_mount(base) };
    let cover = if absolute { &root_cover } else { &base_cover };
    let mut covered = cover.as_deref().map(|m| m.path.as_str());
    let mut name = if absolute { root.name.clone() } else { base.name.clone() };
    let mut parts = VecDeque::new();
    let prepend = |parts: &mut VecDeque<String>, path: &str| {
        if path.ends_with('/') {
            parts.push_front(String::from("."));
        }
        for part in path.rsplit('/').filter(|part| !part.is_empty()) {
            parts.push_front(part.to_string());
        }
    };
    prepend(&mut parts, path);
    let mut links_followed = 0;
    while let Some(component) = parts.pop_front() {
        search_directory(&visible_filesystem(&name, covered), &name)?;
        if component.len() > 255 {
            return Err(LinuxError::ENAMETOOLONG.into());
        }
        match component.as_str() {
            "." => continue,
            ".." => {
                if name != root.name || !visible_filesystem(&name, covered).same_as(&root.file_system) {
                    name.truncate(parent_of(&name).len());
                }
                continue;
            }
            _ => {}
        }
        if name != "/" { name.push('/'); }
        name.push_str(&component);
        if name.len() >= 4096 { return Err(LinuxError::ENAMETOOLONG.into()); }
        if parts.is_empty() && !follow_final { break; }
        let fs = visible_filesystem(&name, covered);
        let target = fs.read_link(&name);
        if let Some(target) = target {
            links_followed += 1;
            if links_followed > 40 { return Err(LinuxError::ELOOP.into()); }
            if target.is_empty() { return Err(AxError::NotFound); }
            if target.starts_with('/') {
                name.clone_from(&root.name);
                covered = root_cover.as_deref().map(|m| m.path.as_str());
            } else {
                name.truncate(parent_of(&name).len());
            }
            prepend(&mut parts, &target);
        }
    }
    let file_system = visible_filesystem(&name, covered);
    Ok(ResolvedPath { name, file_system })
}

fn move_dir_entries<T>(entries: &mut BTreeMap<String, T>, old: &str, new: &str) {
    let names: Vec<_> = entries.keys().filter(|path| under(path, old)).cloned().collect();
    for path in names {
        let value = entries.remove(&path).unwrap();
        entries.insert(alloc::format!("{}{}", new, &path[old.len()..]), value);
    }
}

fn move_dir_names(entries: &mut BTreeSet<String>, old: &str, new: &str) {
    let names: Vec<_> = entries.iter().filter(|path| under(path, old)).cloned().collect();
    for path in names {
        entries.remove(&path);
        entries.insert(alloc::format!("{}{}", new, &path[old.len()..]));
    }
}

fn exchanged_paths<'a>(paths: impl Iterator<Item = &'a String>, left: &str, right: &str)
    -> Vec<(String, String)>
{
    paths.filter_map(|path| {
        let (from, to) = if under(path, left) { (left, right) }
            else if under(path, right) { (right, left) }
            else { return None; };
        Some((path.clone(), alloc::format!("{}{}", to, &path[from.len()..])))
    }).collect()
}

fn exchange_dir_entries<T>(entries: &mut BTreeMap<String, T>, left: &str, right: &str) {
    let moved: Vec<_> = exchanged_paths(entries.keys(), left, right).into_iter()
        .map(|(from, to)| (to, entries.remove(&from).unwrap())).collect();
    entries.extend(moved);
}

fn exchange_dir_names(entries: &mut BTreeSet<String>, left: &str, right: &str) {
    let moved = exchanged_paths(entries.iter(), left, right);
    for (from, _) in &moved { entries.remove(from); }
    entries.extend(moved.into_iter().map(|(_, to)| to));
}

fn parent_of(path: &str) -> &str {
    if path == "/" {
        return "/";
    }
    match path.rfind('/') {
        Some(0) | None => "/",
        Some(i) => &path[..i],
    }
}

fn base_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

pub fn read_range(data: &[u8], offset: u64, count: usize) -> &[u8] {
    let start = usize::try_from(offset)
        .unwrap_or(usize::MAX)
        .min(data.len());
    let length = count.min(data.len() - start);
    &data[start..start + length]
}

fn read_ext4(path: &str) -> Option<Vec<u8>> {
    let meta = axstd::fs::metadata(path).ok()?;
    if meta.is_dir() {
        return None;
    }
    axlog::debug!("[dbg] read_ext4: {} ({} bytes)", path, meta.len());
    axstd::fs::read(path).ok()
}

pub fn read_all(path: &str) -> Option<Vec<u8>> {
    let root = ResolvedPath::at_root("/");
    let resolved = resolve_from(&root, &root, path, true, |_, _| Ok(())).ok()?;
    resolved.file_system.read_all(&resolved)
}

impl FileSystem {
    /// The anonymous shmem mount has a device identity but no pathname in the guest.
    pub fn anonymous_shmem() -> Self {
        static MOUNT: Mutex<Option<FileSystem>> = Mutex::new(None);
        MOUNT.lock().get_or_insert_with(|| {
            let mut fs = MemFs::new(BTreeSet::new());
            let pages = axalloc::global_allocator().managed_memory().0 / (2 * PAGE_SIZE_4K);
            fs.quota = Some(Arc::new(axmm::PageQuota::new(pages)));
            Self(Some(Arc::new(Mount {
                minor: NEXT_ANON_MINOR.fetch_add(1, Ordering::Relaxed),
                attr_lock: Mutex::new(()), path: String::new(), fs: Mutex::new(fs),
                kind: "tmpfs", writers: Arc::new(AtomicIsize::new(0)),
                vfat: None, ext2: None, ext2_inodes: Mutex::new(BTreeMap::new()),
            })))
        }).clone()
    }

    /// Device identity for VMAs. Anonymous mounts get a stable minor until unmount.
    pub fn mapping_device(&self) -> (u32, u32) {
        let (source, fallback) = match &self.0 {
            Some(mount) => (mount.vfat.as_ref().map(|v| v.source()).or_else(|| mount.ext2.as_ref().map(|v| v.source())), mount.minor),
            None => (Some(crate::myfs::root_mount().0), 2),
        };
        source.and_then(crate::drivers::blockdev::lookup)
            .map_or((0, fallback), |node| (node.major, node.minor))
    }

    pub fn is_tmpfs(&self) -> bool { self.0.as_ref().is_some_and(|m| m.kind == "tmpfs") }

    pub fn stats(&self) -> AxResult<FsStats> {
        if let Some(mount) = &self.0 {
            if let Some(volume) = &mount.vfat {
                return volume.stats();
            }
            if let Some(volume) = &mount.ext2 { return Ok(volume.stats()); }
        } else if let Some(stats) = crate::myfs::ext4_stats()? {
            return Ok(stats);
        }
        // RAM mounts share the kernel allocator.
        let (total, free) = axalloc::global_allocator().managed_memory();
        let quota = self.0.as_ref().and_then(|mount| mount.fs.lock().quota.clone());
        let (blocks, available) = quota.map_or((total / PAGE_SIZE_4K, free / PAGE_SIZE_4K), |q| q.capacity());
        Ok(FsStats {
            magic: if self.is_tmpfs() { 0x01021994 } else { 0x858458f6 },
            readonly: self.0.as_ref().is_some_and(|m| m.writers.load(Ordering::Acquire) < 0),
            block_size: 4096,
            blocks: blocks as u64,
            free: available as u64,
            available: available as u64,
            ..FsStats::default()
        })
    }

    pub fn fat_volume(&self) -> Option<&crate::vfat::Volume> { self.0.as_ref()?.vfat.as_ref() }

    pub fn is_vfat(&self) -> bool {
        self.0.as_ref().is_some_and(|mount| mount.vfat.is_some())
    }

    pub fn open_writer(&self) -> AxResult<Option<Arc<MountWriter>>> {
        let Some(mount) = &self.0 else { return Ok(None) };
        mount.writers.fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
            if n < 0 { None } else { n.checked_add(1) }
        }).map_err(|_| AxError::ReadOnlyFilesystem)?;
        Ok(Some(Arc::new(MountWriter(mount.writers.clone()))))
    }

    pub fn require_writable(&self) -> AxResult {
        if self.0.as_ref().is_some_and(|mount| mount.writers.load(Ordering::Acquire) < 0) {
            return Err(AxError::ReadOnlyFilesystem);
        }
        Ok(())
    }

    pub fn require_overlay_mutation(&self) -> AxResult {
        self.require_writable()?;
        if self.is_vfat() {
            return Err(LinuxError::EOPNOTSUPP.into());
        }
        Ok(())
    }

    pub fn sync(&self) -> AxResult {
        if let Some(volume) = self.0.as_ref().and_then(|mount| mount.vfat.as_ref()) {
            volume.sync()?;
        }
        if let Some(volume) = self.0.as_ref().and_then(|mount| mount.ext2.as_ref()) {
            volume.sync()?;
        }
        Ok(())
    }

    pub fn ext2_path<'a>(&self, path: &'a str) -> Option<(&Arc<crate::ext2::Volume>, &'a str)> {
        let mount = self.0.as_ref()?;
        let volume = mount.ext2.as_ref()?;
        let rest = path.strip_prefix(mount.path.as_str())?;
        let relative = if rest.is_empty() { rest } else { rest.strip_prefix('/')? };
        Some((volume, relative))
    }

    pub fn pin_ext2(&self, path: &str) -> Option<FileHandle> {
        let mount = self.0.as_ref()?;
        let (volume, path) = self.ext2_path(path)?;
        let (file, meta) = volume.pin(path).ok()?;
        let mut inodes = mount.ext2_inodes.lock();
        if let Some(existing) = inodes.get(&meta.ino).and_then(Weak::upgrade) {
            return Some(FileHandle(existing));
        }
        inodes.retain(|_, handle| handle.strong_count() != 0);
        let ino = meta.ino;
        let handle = FileHandle::new(meta, FileData::Ext2(file));
        inodes.insert(ino, Arc::downgrade(&handle.0));
        Some(handle)
    }

    pub fn vfat_path<'a>(&self, path: &'a str) -> Option<(&crate::vfat::Volume, &'a str)> {
        let mount = self.0.as_deref()?;
        let volume = mount.vfat.as_ref()?;
        let rest = path.strip_prefix(mount.path.as_str())?;
        let relative = if rest.is_empty() {
            rest
        } else {
            rest.strip_prefix('/')?
        };
        Some((volume, relative))
    }

    pub fn same_as(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        }
    }

    fn overlay(&self) -> &Mutex<MemFs> {
        match self.0.as_deref() {
            Some(mount) => &mount.fs,
            None => root_fs(),
        }
    }

    fn dereference(&self, path: &str) -> Option<String> {
        let mut path = path.to_string();
        for _ in 0..16 {
            let g = self.overlay().lock();
            if let Some(target) = g.symlinks.get(&path) {
                path = if target.starts_with('/') {
                    normalize("", target)
                } else {
                    normalize(parent_of(&path), target)
                };
            } else {
                return Some(path);
            }
        }
        None
    }

    pub fn symlink_metadata(&self, path: &str) -> Option<Meta> {
        if let Some((volume, relative)) = self.ext2_path(path) {
            return volume.metadata(relative).filter(|m| m.mode & 0o170000 == 0o120000);
        }
        let fs = self.overlay().lock();
        let target = fs.symlinks.get(path)?;
        let (uid, gid) = fs.owners.get(path).copied().unwrap_or_default();
        Some(Meta { times: fs.path_times.get(path).copied().unwrap_or_default(), size: target.len() as u64, is_dir: false, mode: 0o120777,
            ino: hash_path(path), blocks: 0, uid, gid, nlink: 1 })
    }

    fn base_metadata(&self, path: &str) -> Option<Meta> {
        if self.0.is_some() { return None; }
        let (is_dir, size, mode, uid, gid, ino, nlink) = if let Some(disk) = crate::myfs::root_metadata(path) {
            (disk.is_dir(), disk.len(), u32::from(disk.mode()), disk.uid(), disk.gid(),
             u64::from(disk.inode_number()), u32::from(disk.links()))
        } else {
            // The VFS also provides synthetic mount-point directories.
            let node = axstd::fs::metadata(path).ok()?;
            (node.is_dir(), node.len(), u32::from(node.permissions().bits()), 0, 0,
             hash_path(path), if node.is_dir() { 2 } else { 1 })
        };
        Some(Meta {
            times: FileTimes::default(), size: if is_dir { 512 } else { size }, is_dir,
            mode: (if is_dir { 0o040000 } else { 0o100000 }) | (mode & 0o7777),
            ino, blocks: size.div_ceil(512), uid, gid, nlink,
        })
    }

    fn overlay_meta(&self, mut meta: Meta, overlay: &MemFs, path: &str) -> Meta {
        if let Some(perm) = overlay.modes.get(path) { meta.mode = (meta.mode & !0o7777) | perm; }
        if let Some((uid, gid)) = overlay.owners.get(path) { meta.uid = *uid; meta.gid = *gid; }
        if let Some(times) = overlay.path_times.get(path) { meta.times = *times; }
        meta
    }

    fn path_meta(&self, overlay: &MemFs, path: &str, is_dir: bool, size: u64) -> Meta {
        let (uid, gid) = overlay.owners.get(path).copied().unwrap_or_default();
        let default_mode = if is_dir && self.0.is_none() && matches!(path, "/tmp" | "/var/tmp") { 0o1777 } else if is_dir { 0o755 } else { 0o644 };
        let perm = overlay.modes.get(path).copied().unwrap_or(default_mode);
        Meta {
            times: overlay.path_times.get(path).copied().unwrap_or_default(),
            size,
            is_dir,
            mode: if is_dir {
                0o040000 | perm
            } else {
                0o100000 | perm
            },
            ino: hash_path(path),
            blocks: size.div_ceil(512),
            uid,
            gid,
            nlink: if is_dir { 2 } else { 1 },
        }
    }

    /// Pin the regular file behind a path without copying its EXT4 contents.
    /// Synthetic entries and VFAT continue to use their own lookup paths.
    pub fn open_file(&self, path: &str) -> Option<FileHandle> {
        self.open_regular(path, 40)
    }

    fn open_regular(&self, path: &str, links_left: usize) -> Option<FileHandle> {
        if let Some((volume, relative)) = self.ext2_path(path) {
            return (volume.metadata(relative)?.mode & 0o170000 == 0o100000).then(|| self.pin_ext2(path)).flatten();
        }
        if self.is_vfat() {
            return None;
        }
        let path = self.dereference(path)?;
        {
            let overlay = self.overlay().lock();
            if let Some(file) = overlay.files.get(&path) {
                return Some(file.clone());
            }
            if overlay.removed.contains(&path) || overlay.dirs.contains(&path) || overlay.special.contains_key(&path) {
                return None;
            }
        }

        let base = self.base_metadata(&path)?;
        if base.is_dir { return None; }
        if let Some(target) = crate::myfs::root_read_link(&path) {
            // A symlink names the target without increasing its hard-link count.
            let resolved = normalize(parent_of(&path), &target);
            return self.open_regular(&resolved, links_left.checked_sub(1)?);
        }
        let mut overlay = self.overlay().lock();
        if let Some(file) = overlay.files.get(&path) {
            return Some(file.clone());
        }
        if overlay.removed.contains(&path)
            || overlay.dirs.contains(&path)
            || overlay.symlinks.contains_key(&path) || overlay.special.contains_key(&path)
        {
            return None;
        }
        let meta = self.overlay_meta(base, &overlay, &path);
        let file = if meta.nlink > 1 {
            overlay.disk_hardlinks.entry(meta.ino).or_insert_with(||
                FileHandle::new(meta, FileData::Ext4(path.clone(), Weak::new()))).clone()
        } else {
            FileHandle::new(meta, FileData::Ext4(path.clone(), Weak::new()))
        };
        overlay.files.insert(path, file.clone());
        Some(file)
    }

    /// Regular and special inodes own their timestamps. Directory and symlink
    /// namespace entries store them with the other overlay attributes.
    pub fn set_times(&self, path: &str, update: &TimeUpdate, cred: &crate::cred::Cred) -> AxResult {
        self.require_writable()?;
        let _attributes = self.attribute_lock().lock();
        if self.ext2_path(path).is_some() {
            return self.pin_ext2(path).ok_or(AxError::NotFound)?.set_times(update, cred);
        }
        if let Some((volume, relative)) = self.vfat_path(path) {
            let mut meta = self.metadata(path).ok_or(AxError::NotFound)?;
            update.apply(&mut meta, InodeFlags::default(), cred)?;
            return volume.set_times(relative, update);
        }
        let symlink = self.symlink_metadata(path);
        if symlink.is_none() {
            if let Some(file) = self.open_file(path) { return file.set_times(update, cred); }
            if let Some(node) = self.special_node(path) { return node.set_times(update, cred); }
            if let Some(dir) = self.pin_directory(path) {
                return dir.lock().set_times(update, cred);
            }
        }
        let mut meta = symlink.or_else(|| self.metadata(path)).ok_or(AxError::NotFound)?;
        let mut fs = self.overlay().lock();
        update.apply(&mut meta, fs.flags(path), cred)?;
        fs.path_times.insert(path.into(), meta.times);
        Ok(())
    }

    pub fn special_node(&self, path: &str) -> Option<Arc<SpecialNode>> {
        self.overlay().lock().special.get(path).cloned()
    }

    pub fn metadata(&self, path: &str) -> Option<Meta> {
        if let Some((volume, relative)) = self.ext2_path(path) { return volume.metadata(relative); }
        if let Some((volume, relative)) = self.vfat_path(path) {
            return volume.metadata(relative);
        }

        let target = self.dereference(path)?;
        let lookup = |overlay: &MemFs| {
            if let Some(node) = overlay.special.get(&target) { return Some(node.metadata()); }
            if let Some(file) = overlay.files.get(&target) {
                return Some(file.metadata());
            }
            if let Some(dir) = overlay.dir_flags.get(&target) {
                return Some(dir.lock().meta.clone());
            }
            if overlay.dirs.contains(&target) {
                return Some(self.path_meta(overlay, &target, true, 512));
            }
            None
        };
        {
            let overlay = self.overlay().lock();
            if overlay.removed.contains(&target) {
                return None;
            }
            if let Some(meta) = lookup(&overlay) {
                return Some(meta);
            }
        }
        let base = self.base_metadata(&target)?;
        let overlay = self.overlay().lock();
        if overlay.removed.contains(&target) {
            return None;
        }
        lookup(&overlay).or_else(|| overlay.disk_hardlinks.get(&base.ino).map(FileHandle::metadata))
            .or_else(|| Some(self.overlay_meta(base, &overlay, &target)))
    }

    // Namespace changes check several inodes. Serialize them with SETFLAGS
    // so the decision and directory entry update form a single operation.
    pub fn attribute_lock(&self) -> &Mutex<()> {
        self.0.as_ref().map_or(&ROOT_ATTR_LOCK, |mount| &mount.attr_lock)
    }

    pub fn directory_flags(&self, path: &str) -> Option<Arc<Mutex<DirectoryFlags>>> {
        let _attributes = self.attribute_lock().lock();
        self.pin_directory(path)
    }

    fn pin_directory(&self, path: &str) -> Option<Arc<Mutex<DirectoryFlags>>> {
        if self.ext2_path(path).is_some() || self.is_vfat() { return None; }
        if let Some(dir) = self.overlay().lock().dir_flags.get(path).cloned() {
            return Some(dir);
        }
        let meta = self.metadata(path)?;
        if !meta.is_dir { return None; }
        let dir = Arc::new(Mutex::new(DirectoryFlags { flags: InodeFlags::default(), meta }));
        Some(self.overlay().lock().dir_flags.entry(path.into()).or_insert(dir).clone())
    }

    /// Follow an open directory across rename. Unlinked directories no longer
    /// have a name in this mount, even if their old path has been reused.
    pub fn open_dir_path(&self, path: &str, dir: &Arc<Mutex<DirectoryFlags>>) -> Option<String> {
        let fs = self.overlay().lock();
        if fs.dir_flags.get(path).is_some_and(|entry| Arc::ptr_eq(entry, dir)) {
            return Some(path.into());
        }
        fs.dir_flags.iter().find_map(|(name, entry)| Arc::ptr_eq(entry, dir).then(|| name.clone()))
    }

    pub fn inode_flags(&self, path: &str) -> InodeFlags {
        if let Some((volume, relative)) = self.ext2_path(path) {
            return volume.flags(relative).unwrap_or_default();
        }
        if !self.overlay().lock().disk_hardlinks.is_empty() {
            self.pin_disk_hardlink(path);
        }
        self.overlay().lock().flags(path)
    }

    pub fn check_attr_change(&self, path: &str) -> AxResult {
        self.inode_flags(path).check_write(false)
    }

    pub fn check_child_change(&self, child: &str, adding: bool) -> AxResult {
        self.inode_flags(parent_of(child)).check_write(adding)
    }

    pub fn change_attr(&self, path: &str, change: AttrChange, cred: &crate::cred::Cred) -> AxResult {
        self.require_writable()?;
        let _attributes = self.attribute_lock().lock();
        if self.ext2_path(path).is_some() {
            return self.pin_ext2(path).ok_or(AxError::NotFound)?.change_attr(change, cred);
        }
        if let Some((volume, relative)) = self.vfat_path(path) {
            return volume.set_attr(relative, change, cred);
        }
        if let Some(mut link) = self.symlink_metadata(path) {
            if matches!(change, AttrChange::Mode(_)) { return Err(AxError::OperationNotSupported); }
            change.apply(&mut link, cred)?;
            let mut fs = self.overlay().lock();
            fs.owners.insert(path.into(), (link.uid, link.gid));
            fs.path_times.insert(path.into(), link.times);
            return Ok(());
        }
        if let Some(node) = self.special_node(path) { return node.change_attr(change, cred); }
        if let Some(file) = self.open_file(path) { return file.change_attr(change, cred); }
        let dir = self.pin_directory(path).ok_or(AxError::NotFound)?;
        dir.lock().change_attr(change, cred)
    }

    pub fn set_mode(&self, path: &str, mode: u32) -> AxResult {
        self.change_attr(path, AttrChange::Mode(mode), &crate::cred::Cred::root())
    }

    pub fn check_special_parent(&self, path: &str, cred: &crate::cred::Cred, remove: bool) -> AxResult {
        let parent = self.metadata(parent_of(path)).ok_or(AxError::NotFound)?;
        if !parent.is_dir { return Err(AxError::NotADirectory); }
        if !parent.allows(&cred, 3) { return Err(AxError::PermissionDenied); }
        if remove && parent.mode & 0o1000 != 0 && cred.fsuid != 0 && parent.uid != cred.fsuid {
            if self.metadata(path).is_some_and(|m| m.uid != cred.fsuid) {
                return Err(LinuxError::EPERM.into());
            }
        }
        Ok(())
    }

    pub fn exists(&self, path: &str) -> bool {
        self.metadata(path).is_some()
    }

    pub fn ino(&self, path: &str) -> u64 {
        self.metadata(path)
            .map(|m| m.ino)
            .unwrap_or_else(|| hash_path(path))
    }

    pub fn is_dir(&self, path: &str) -> bool {
        self.metadata(path).is_some_and(|m| m.is_dir)
    }

    /// Read a file, preferring the RAM overlay.
    pub fn read_all(&self, path: &str) -> Option<Vec<u8>> {
        if let Some((volume, relative)) = self.vfat_path(path) {
            return volume.read_all(relative);
        }
        self.open_file(path)?.read_all()
    }


    /// Publish a completed diagnostic image under the normal writable overlay.
    /// Validate the final directory entry without following a symlink. Holding
    /// the namespace and attribute locks binds all checks to the chosen inode.
    #[cfg(has_user_trap)]
    pub fn write_core(&self, path: &str, cred: &crate::cred::Cred, data: Vec<u8>) -> AxResult {
        self.require_overlay_mutation()?;
        if self.ext2_path(path).is_some() { return Err(AxError::OperationNotSupported); }
        let _mount_writer = self.open_writer()?;
        // Hydrate ordinary lower-layer metadata through the existing inode cache.
        // The final entry is checked again under the overlay lock.
        let base = self.base_metadata(path);
        let disk_link = self.0.is_none() && crate::myfs::root_read_link(path).is_some();
        if base.as_ref().is_some_and(|m| m.mode & 0o170000 == 0o100000) && !disk_link {
            let _ = self.open_file(path);
        }
        let _attributes = self.attribute_lock().lock();
        let parent_name = parent_of(path);
        let directory = self.pin_directory(parent_name).ok_or(AxError::NotADirectory)?;
        let mut fs = self.overlay().lock();
        if !fs.dir_flags.get(parent_name).is_some_and(|entry| Arc::ptr_eq(entry, &directory))
            || fs.symlinks.contains_key(path) || fs.dirs.contains(path) || fs.special.contains_key(path) {
            return Err(AxError::PermissionDenied);
        }
        let gid = {
            let parent = directory.lock();
            if !parent.meta.allows(cred, 3) { return Err(AxError::PermissionDenied); }
            parent.flags.check_write(false)?;
            if parent.meta.mode & 0o2000 != 0 { parent.meta.gid } else { cred.fsgid }
        };
        let previous = fs.files.get(path).cloned();
        if let Some(file) = &previous {
            let inode = file.0.lock();
            let meta = &inode.meta;
            if meta.mode & 0o170000 != 0o100000 || meta.nlink != 1 || meta.uid != cred.fsuid
                || !meta.allows(cred, 2) { return Err(AxError::PermissionDenied); }
            inode.flags.check_write(false)?;
            drop(inode);
        } else if base.is_some() && !fs.removed.contains(path) {
            return Err(AxError::PermissionDenied);
        }
        // Install a fresh owner-only inode. Open descriptors or shared mappings
        // of an earlier core cannot observe this process's private memory.
        fs.install_regular(path, data, 0o600, cred.fsuid, gid)?;
        if let Some(file) = previous { fs.drop_link(&file); }
        fs.removed.remove(path);
        Ok(())
    }

    /// Create a directory or regular file with the caller's filesystem IDs.
    /// Keep new contents and inode attributes under the same overlay lock.
    pub fn create_user_node(&self, path: &str, kind: CreateKind, exclusive: bool,
                            mut mode: u32, cred: crate::cred::Cred) -> AxResult {
        let directory = matches!(kind, CreateKind::Directory);
        if matches!(kind, CreateKind::Special { .. }) {
            self.require_overlay_mutation()?;
            if self.ext2_path(path).is_some() { return Err(AxError::OperationNotSupported); }
        }
        let parent = self.metadata(parent_of(path)).ok_or(AxError::NotFound)?;
        if !parent.is_dir {
            return Err(AxError::NotADirectory);
        }
        if !parent.allows(&cred, 3) {
            return Err(AxError::PermissionDenied);
        }
        if let Some((volume, relative)) = self.vfat_path(path) {
            return if directory { volume.create_dir(relative) } else { volume.create_file(relative, exclusive) };
        }
        let gid = if parent.mode & 0o2000 != 0 {
            if directory { mode |= 0o2000; }
            parent.gid
        } else {
            cred.fsgid
        };
        if !directory && cred.fsuid != 0 && !cred.in_group(gid) && mode & 0o010 != 0 {
            mode &= !0o2000;
        }
        let _attributes = self.attribute_lock().lock();
        if let Some((volume, relative)) = self.ext2_path(path) {
            return volume.create(relative, directory, exclusive, mode, cred.fsuid, gid);
        }
        let mut fs = self.overlay().lock();
        if fs.dirs.contains(path) || fs.files.contains_key(path) || fs.special.contains_key(path) || fs.symlinks.contains_key(path) {
            return if exclusive { Err(AxError::AlreadyExists) } else { Ok(()) };
        }
        let inherited = fs.flags(parent_of(path));
        inherited.check_write(true)?;
        if let CreateKind::Special { file_type, device } = kind {
            let node = SpecialNode::new(file_type | (mode & 0o7777), device, cred.fsuid, gid);
            fs.special.insert(path.into(), Arc::new(node));
            fs.removed.remove(path);
            return Ok(());
        }
        if directory {
            fs.dirs.insert(path.into());
            let flags = inherited.inherited();
            fs.modes.insert(path.into(), mode & 0o7777);
            fs.owners.insert(path.into(), (cred.fsuid, gid));
            let mut meta = self.path_meta(&fs, path, true, 512);
            meta.ino = NEXT_RAM_INO.fetch_add(1, Ordering::Relaxed);
            fs.dir_flags.insert(path.into(), Arc::new(Mutex::new(DirectoryFlags { flags, meta })));
        } else {
            fs.install_regular(path, Vec::new(), mode, cred.fsuid, gid)?;
        }
        fs.removed.remove(path);
        Ok(())
    }

    pub fn create_file(&self, path: &str, exclusive: bool) -> AxResult {
        if let Some((volume, relative)) = self.ext2_path(path) { return volume.create(relative, false, exclusive, 0o666, 0, 0); }
        if let Some((volume, relative)) = self.vfat_path(path) {
            return volume.create_file(relative, exclusive);
        }
        if self.open_file(path).is_some() {
            return if exclusive {
                Err(AxError::AlreadyExists)
            } else {
                Ok(())
            };
        }
        if self.is_dir(path) {
            return Err(AxError::IsADirectory);
        }
        if !self.is_dir(parent_of(path)) {
            return Err(AxError::NotFound);
        }

        let mut overlay = self.overlay().lock();
        if overlay.files.contains_key(path) {
            return if exclusive {
                Err(AxError::AlreadyExists)
            } else {
                Ok(())
            };
        }
        if overlay.dirs.contains(path) || overlay.symlinks.contains_key(path) {
            return Err(AxError::AlreadyExists);
        }
        let mut meta = self.path_meta(&overlay, path, false, 0);
        meta.ino = NEXT_RAM_INO.fetch_add(1, Ordering::Relaxed);
        let file = FileHandle::new(meta, overlay.new_file_data(Vec::new())?);
        overlay.files.insert(path.to_string(), file);
        overlay.removed.remove(path);
        Ok(())
    }

    pub fn create_dir(&self, path: &str) -> AxResult {
        if let Some((volume, relative)) = self.ext2_path(path) { return volume.create(relative, true, false, 0o777, 0, 0); }
        if let Some((volume, relative)) = self.vfat_path(path) {
            return volume.create_dir(relative);
        }
        if path == "/" {
            return Ok(());
        }
        if self.exists(path) {
            return if self.is_dir(path) {
                Ok(())
            } else {
                Err(AxError::NotFound)
            };
        }
        if self.0.is_some() {
            if !self.is_dir(parent_of(path)) {
                return Err(AxError::NotFound);
            }
            self.overlay().lock().dirs.insert(path.to_string());
            return Ok(());
        }
        let mut g = self.overlay().lock();
        let mut cur = String::new();
        for p in path.split('/') {
            if p.is_empty() {
                continue;
            }
            cur.push('/');
            cur.push_str(p);
            g.dirs.insert(cur.clone());
            g.removed.remove(&cur);
        }
        Ok(())
    }

    /// Create a symbolic link. Returns false if the link path already exists.
    pub fn create_symlink(&self, target: &str, link: &str) -> bool {
        self.create_symlink_owned(target, link, 0, 0)
    }

    pub fn create_symlink_owned(&self, target: &str, link: &str, uid: u32, gid: u32) -> bool {
        if let Some((volume, relative)) = self.ext2_path(link) { return volume.symlink(target, relative, uid, gid).is_ok(); }
        if self.exists(link) {
            return false;
        }
        let parent = parent_of(link);
        if !self.is_dir(parent) {
            return false;
        }
        let mut g = self.overlay().lock();
        if g.symlinks.contains_key(link) || g.files.contains_key(link) || g.dirs.contains(link) || g.special.contains_key(link) {
            return false;
        }
        g.symlinks.insert(link.to_string(), target.to_string());
        g.owners.insert(link.to_string(), (uid, gid));
        g.removed.remove(link);
        true
    }

    pub fn read_link(&self, path: &str) -> Option<String> {
        if let Some((volume, relative)) = self.ext2_path(path) { return volume.read_link(relative); }
        {
            let fs = self.overlay().lock();
            if let Some(target) = fs.symlinks.get(path) { return Some(target.clone()); }
            if self.0.is_some() || fs.removed.contains(path) || fs.files.contains_key(path)
                || fs.dirs.contains(path) || fs.special.contains_key(path) { return None; }
        }
        crate::myfs::root_read_link(path)
    }

    /// Create a second directory entry for an openable regular file.
    pub fn link(&self, old: &str, new: &str) -> bool {
        if self.exists(new) || !self.is_dir(parent_of(new)) {
            return false;
        }
        {
            let mut fs = self.overlay().lock();
            if let Some(node) = fs.special.get(old).cloned() {
                if fs.special.contains_key(new) || fs.files.contains_key(new)
                    || fs.dirs.contains(new) || fs.symlinks.contains_key(new) { return false; }
                node.links.fetch_add(1, Ordering::Relaxed);
                fs.special.insert(new.into(), node);
                fs.removed.remove(new);
                return true;
            }
        }
        let Some(file) = self.open_file(old) else {
            return false;
        };
        let mut overlay = self.overlay().lock();
        if !overlay
            .files
            .get(old)
            .is_some_and(|entry| entry.same_file(&file))
            || overlay.files.contains_key(new)
            || overlay.dirs.contains(new) || overlay.special.contains_key(new)
            || overlay.symlinks.contains_key(new)
        {
            return false;
        }
        {
            let mut inode = file.0.lock();
            let Some(count) = inode.meta.nlink.checked_add(1) else {
                return false;
            };
            inode.meta.nlink = count;
        }
        overlay.files.insert(new.to_string(), file);
        overlay.removed.remove(new);
        true
    }

    pub fn check_unlink_parent(&self, path: &str, cred: &crate::cred::Cred) -> AxResult {
        self.check_child_change(path, false)?;
        self.check_attr_change(path)?;
        let parent = self.metadata(parent_of(path)).ok_or(AxError::NotFound)?;
        if !parent.is_dir {
            return Err(AxError::NotADirectory);
        }
        if !parent.allows(cred, 3) {
            return Err(AxError::PermissionDenied);
        }
        if parent.mode & 0o1000 != 0 && cred.fsuid != 0 && cred.fsuid != parent.uid {
            let owner = {
                let fs = self.overlay().lock();
                fs.symlinks.contains_key(path).then(|| fs.owners.get(path).map_or(0, |ids| ids.0))
            };
            let owner = owner.or_else(|| self.metadata(path).map(|m| m.uid)).ok_or(AxError::NotFound)?;
            if owner != cred.fsuid {
                return Err(AxError::from(LinuxError::EPERM));
            }
        }
        Ok(())
    }

    pub fn remove_file(&self, path: &str) -> bool {
        self.pin_disk_hardlink(path);
        let has_base = self.base_metadata(path).is_some_and(|meta| !meta.is_dir);
        let mut overlay = self.overlay().lock();
        if overlay.dirs.contains(path) {
            return false;
        }
        let special = overlay.special.remove(path);
        if let Some(node) = &special { node.links.fetch_sub(1, Ordering::Relaxed); }
        let removed_link = overlay.symlinks.remove(path).is_some();
        let removed_file = overlay.files.remove(path);
        if let Some(file) = &removed_file {
            overlay.drop_link(file);
        }
        let removed_base = has_base && overlay.removed.insert(path.to_string());
        if special.is_some() || removed_link || removed_file.is_some() || removed_base {
            overlay.modes.remove(path);
            overlay.owners.remove(path);
            overlay.path_times.remove(path);
            return true;
        }
        false
    }

    pub fn remove_dir(&self, path: &str) -> bool {
        let mut g = self.overlay().lock();
        if path == "/"
            || self.0.as_ref().is_some_and(|mount| mount.path == path)
            || !g.dirs.contains(path)
        {
            return false;
        }
        let prefix = alloc::format!("{}/", path);
        if g.special.keys().any(|p| p.starts_with(&prefix)) || g.files.keys().any(|p| p.starts_with(&prefix))
            || g.dirs.iter().any(|p| p.starts_with(&prefix))
            || g.symlinks.keys().any(|p| p.starts_with(&prefix))
        {
            return false;
        }
        if let Some(dir) = g.dir_flags.remove(path) { dir.lock().meta.nlink = 0; }
        g.dirs.remove(path);
        g.path_times.remove(path);
        true
    }

    pub fn read_at(&self, path: &str, offset: u64, count: usize) -> AxResult<Vec<u8>> {
        if let Some((volume, relative)) = self.vfat_path(path) {
            return volume.read_at(relative, offset, count);
        }
        self.open_file(path)
            .ok_or(AxError::NotFound)?
            .read_at(offset, count)
    }

    pub fn write_at(&self, path: &str, offset: Option<u64>, data: &[u8]) -> AxResult<(usize, u64)> {
        self.write_limited(path, offset, data, &FileSizeLimit::new(u64::MAX))
    }

    pub fn write_limited(&self, path: &str, offset: Option<u64>, data: &[u8], limit: &FileSizeLimit) -> AxResult<(usize, u64)> {
        if let Some((volume, relative)) = self.vfat_path(path) {
            return volume.write_at(relative, offset, data, limit);
        }
        let file = if let Some(file) = self.open_file(path) {
            file
        } else {
            self.create_file(path, false)?;
            self.open_file(path).ok_or(AxError::NotFound)?
        };
        file.write_at(offset, data, limit)
    }

    pub fn truncate(&self, path: &str, len: usize) -> AxResult {
        self.truncate_checked(path, None, len, |_| Ok(()))
    }

    /// A held descriptor pins its inode through rename or unlink.
    pub fn truncate_checked(&self, path: &str, pinned: Option<&FileHandle>, len: usize,
                            check_growth: impl FnOnce(u64) -> AxResult) -> AxResult {
        if let Some(file) = pinned { return file.truncate_checked(len, check_growth); }
        if let Some((volume, relative)) = self.vfat_path(path) {
            return volume.truncate(relative, len as u64, check_growth);
        }
        self.open_file(path).ok_or(AxError::NotFound)?.truncate_checked(len, check_growth)
    }

    /// Move a directory owned by the RAM overlay and its complete namespace.
    pub fn rename_directory(&self, old: &str, new: &str, no_replace: bool) -> AxResult {
        if old == "/" || new == "/" { return Err(LinuxError::EBUSY.into()); }
        if under(new, old) { return Err(AxError::InvalidInput); }
        if !self.is_dir(parent_of(new)) {
            return Err(if self.exists(parent_of(new)) { AxError::NotADirectory } else { AxError::NotFound });
        }
        if self.0.is_none() && axstd::fs::metadata(old).is_ok() {
            // A lower-layer subtree cannot be moved by rekeying its upper entries.
            return Err(LinuxError::EXDEV.into());
        }
        let lower_dst = self.0.is_none() && axstd::fs::metadata(new).is_ok();
        let dst_entries = self.list_dir(new);
        if lower_dst && dst_entries.as_ref().is_some_and(|entries| !entries.is_empty()) {
            return Err(AxError::DirectoryNotEmpty);
        }
        let mut g = self.overlay().lock();
        if !g.dirs.contains(old) { return Err(AxError::NotFound); }
        if no_replace && (g.has_entry(new) || lower_dst && !g.removed.contains(new)) {
            return Err(AxError::AlreadyExists);
        }
        if g.special.contains_key(new) || g.files.contains_key(new) || g.symlinks.contains_key(new)
            || (lower_dst && !g.removed.contains(new) && dst_entries.is_none()) {
            return Err(AxError::NotADirectory);
        }
        let is_child = |name: &String| name != new && under(name, new);
        if g.special.keys().any(is_child) || g.dirs.iter().any(is_child) || g.files.keys().any(is_child)
            || g.symlinks.keys().any(is_child) {
            return Err(AxError::DirectoryNotEmpty);
        }
        g.modes.remove(new);
        g.owners.remove(new);
        g.removed.remove(new);
        if let Some(dir) = g.dir_flags.remove(new) { dir.lock().meta.nlink = 0; }
        move_dir_entries(&mut g.dir_flags, old, new);
        move_dir_names(&mut g.dirs, old, new);
        move_dir_names(&mut g.removed, old, new);
        move_dir_entries(&mut g.files, old, new);
        move_dir_entries(&mut g.special, old, new);
        move_dir_entries(&mut g.symlinks, old, new);
        move_dir_entries(&mut g.modes, old, new);
        move_dir_entries(&mut g.owners, old, new);
        move_dir_entries(&mut g.path_times, old, new);
        Ok(())
    }

    /// Swap overlay directory entries and any descendants under one namespace lock.
    /// The caller holds the filesystem attribute lock across both permission checks.
    pub fn exchange(&self, left: &str, right: &str) -> AxResult {
        if left == "/" || right == "/" { return Err(LinuxError::EBUSY.into()); }
        if under(left, right) || under(right, left) { return Err(AxError::InvalidInput); }
        for path in [left, right] {
            if self.base_metadata(path).is_some_and(|meta| meta.is_dir) {
                // The read-only backing tree cannot follow an exchanged directory.
                return Err(LinuxError::EXDEV.into());
            }
            // Pin any backing regular inode to its original disk location.
            if self.read_link(path).is_none() { self.open_file(path); }
        }
        let mut fs = self.overlay().lock();
        if !fs.has_entry(left) || !fs.has_entry(right) {
            return Err(AxError::InvalidInput);
        }
        exchange_dir_entries(&mut fs.files, left, right);
        exchange_dir_entries(&mut fs.special, left, right);
        exchange_dir_entries(&mut fs.symlinks, left, right);
        exchange_dir_entries(&mut fs.dir_flags, left, right);
        exchange_dir_entries(&mut fs.modes, left, right);
        exchange_dir_entries(&mut fs.owners, left, right);
        exchange_dir_entries(&mut fs.path_times, left, right);
        exchange_dir_names(&mut fs.dirs, left, right);
        exchange_dir_names(&mut fs.removed, left, right);
        Ok(())
    }

    fn pin_disk_hardlink(&self, path: &str) {
        if self.base_metadata(path).is_some_and(|m| !m.is_dir && m.nlink > 1)
            && self.read_link(path).is_none()
        {
            self.open_file(path);
        }
    }

    pub fn rename(&self, old: &str, new: &str, no_replace: bool) -> AxResult {
        self.pin_disk_hardlink(new);
        let lower_target = self.base_metadata(new);
        {
            let mut fs = self.overlay().lock();
            if let Some(node) = fs.special.get(old).cloned() {
                if no_replace && (fs.has_entry(new) || lower_target.is_some() && !fs.removed.contains(new)) {
                    return Err(AxError::AlreadyExists);
                }
                if fs.special.get(new).is_some_and(|other| Arc::ptr_eq(&node, other)) { return Ok(()); }
                fs.special.remove(old);
                if let Some(dest) = fs.special.insert(new.into(), node) {
                    dest.links.fetch_sub(1, Ordering::Relaxed);
                }
                if let Some(file) = fs.files.remove(new) { fs.drop_link(&file); }
                fs.symlinks.remove(new);
                fs.modes.remove(new);
                fs.owners.remove(new);
                fs.removed.remove(new);
                fs.removed.insert(old.into());
                return Ok(());
            }
        }
        if !self.is_dir(parent_of(new)) {
            return Err(AxError::Io);
        }
        let old_is_ext4 = self.base_metadata(old).is_some();
        let new_is_base_dir = lower_target.as_ref().is_some_and(|meta| meta.is_dir);
        let source = if self.read_link(old).is_some() {
            None
        } else {
            self.open_file(old)
        };

        let mut overlay = self.overlay().lock();
        if no_replace && (overlay.has_entry(new) || lower_target.is_some() && !overlay.removed.contains(new)) {
            return Err(AxError::AlreadyExists);
        }
        if overlay.dirs.contains(new)
            || (new_is_base_dir && !overlay.files.contains_key(new) && !overlay.symlinks.contains_key(new))
        {
            return Err(AxError::Io);
        }
        if let Some(file) = source {
            if !overlay
                .files
                .get(old)
                .is_some_and(|entry| entry.same_file(&file))
            {
                return Err(AxError::Io);
            }
            if overlay
                .files
                .get(new)
                .is_some_and(|entry| entry.same_file(&file))
            {
                return Ok(());
            }
            overlay.files.remove(old);
            if let Some(replaced) = overlay.files.insert(new.to_string(), file) {
                overlay.drop_link(&replaced);
            }
            overlay.symlinks.remove(new);
            if let Some(node) = overlay.special.remove(new) { node.links.fetch_sub(1, Ordering::Relaxed); }
        } else if let Some(target) = overlay.symlinks.remove(old) {
            if let Some(replaced) = overlay.files.remove(new) {
                overlay.drop_link(&replaced);
            }
            if let Some(node) = overlay.special.remove(new) { node.links.fetch_sub(1, Ordering::Relaxed); }
            overlay.symlinks.insert(new.to_string(), target);
        } else {
            return Err(AxError::Io);
        }
        overlay.modes.remove(old);
        overlay.modes.remove(new);
        overlay.owners.remove(old);
        overlay.owners.remove(new);
        overlay.removed.remove(new);
        if old_is_ext4 {
            overlay.removed.insert(old.to_string());
        }
        Ok(())
    }

    /// Return `(name, is_dir)` entries, excluding "." and "..".
    pub fn list_dir(&self, path: &str) -> Option<Vec<(String, bool)>> {
        if let Some((volume, relative)) = self.ext2_path(path) { return volume.list_dir(relative); }
        if let Some((volume, relative)) = self.vfat_path(path) {
            return volume.list_dir(relative);
        }
        let mut result: BTreeMap<String, bool> = BTreeMap::new();
        let g = self.overlay().lock();
        if g.removed.contains(path) {
            return None;
        }
        let overlay_dir = g.dirs.contains(path);
        let overlay_children: Vec<(String, bool)> = g
            .files
            .keys().chain(g.special.keys())
            .filter(|p| parent_of(p) == path)
            .map(|p| (base_name(p).to_string(), false))
            .chain(
                g.dirs
                    .iter()
                    .filter(|p| *p != path && parent_of(p) == path)
                    .map(|p| (base_name(p).to_string(), true)),
            )
            .chain(
                g.symlinks
                    .keys()
                    .filter(|p| parent_of(p) == path)
                    .map(|p| (base_name(p).to_string(), false)),
            )
            .collect();
        let removed = g.removed.clone();
        drop(g);

        if !overlay_dir && !self.is_dir(path) {
            return None;
        }
        for (name, dir) in overlay_children {
            result.insert(name, dir);
        }

        if self.0.is_some() {
            return Some(result.into_iter().collect());
        }
        if let Ok(iter) = axstd::fs::read_dir(path) {
            for e in iter.flatten() {
                let name = e.file_name();
                let full = if path == "/" {
                    alloc::format!("/{}", name)
                } else {
                    alloc::format!("{}/{}", path, name)
                };
                if removed.contains(&full) {
                    continue;
                }
                result.insert(name, e.file_type().is_dir());
            }
        }
        Some(result.into_iter().collect())
    }
}
