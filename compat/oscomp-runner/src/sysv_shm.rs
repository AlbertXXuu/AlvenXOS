//! System V shared memory for the Linux user ABI.

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::ops::Range;

use axerrno::{AxError, AxResult, LinuxError};
use axhal::paging::MappingFlags;
use axmm::SharedPages;
use axstd::sync::Mutex;
use memory_addr::{PAGE_SIZE_4K, VirtAddr, VirtAddrRange};

use crate::cred::Cred;
use crate::process::layout;
use crate::task::current_pcb;
use crate::{syscall, uaccess};

const IPC_PRIVATE: i32 = 0;
const IPC_CREAT: usize = 0o1000;
const IPC_EXCL: usize = 0o2000;
const IPC_RMID: usize = 0;
const IPC_SET: usize = 1;
const IPC_STAT: usize = 2;
const IPC_64: usize = 0x100;
const PERMISSIONS: usize = 0o777;
const SHM_RDONLY: usize = 0o10000;
const SHM_RND: usize = 0o20000;
const SHM_REMAP: usize = 0o40000;
const SHM_EXEC: usize = 0o100000;
const SHM_NORESERVE: usize = 0o10000;
const SHM_DEST: u32 = 0o1000;
const MAX_SEGMENTS: usize = 4096;
const SHMID_DS_SIZE: usize = 112;

static SEGMENTS: Mutex<SegmentTable> = Mutex::new(SegmentTable {
    next_id: 1,
    records: BTreeMap::new(),
});

struct Segment {
    key: i32,
    bytes: usize,
    uid: u32,
    gid: u32,
    cuid: u32,
    cgid: u32,
    mode: u32,
    created_by: i32,
    last_pid: i32,
    atime: u64,
    dtime: u64,
    ctime: u64,
    nattch: usize,
    removed: bool,
    frames: Arc<SharedPages>,
}

impl Segment {
    fn new(key: i32, bytes: usize, mode: u32, cred: Cred, pid: i32) -> Self {
        Self {
            key,
            bytes,
            uid: cred.euid,
            gid: cred.egid,
            cuid: cred.euid,
            cgid: cred.egid,
            mode,
            created_by: pid,
            last_pid: 0,
            atime: 0,
            dtime: 0,
            ctime: now(),
            nattch: 0,
            removed: false,
            frames: Arc::new(SharedPages::new()),
        }
    }

    fn check_access(&self, cred: Cred, access: u32) -> AxResult {
        let shift = if cred.euid == self.uid || cred.euid == self.cuid {
            6
        } else if cred.egid == self.gid || cred.egid == self.cgid
            || cred.groups.binary_search(&self.gid).is_ok()
            || cred.groups.binary_search(&self.cgid).is_ok() {
            3
        } else {
            0
        };
        if cred.is_root() || ((self.mode >> shift) & access) == access {
            Ok(())
        } else {
            Err(AxError::PermissionDenied)
        }
    }

    fn check_owner(&self, cred: Cred) -> AxResult {
        if cred.is_root() || cred.euid == self.uid || cred.euid == self.cuid {
            Ok(())
        } else {
            Err(LinuxError::EPERM.into())
        }
    }

    fn stat(&self) -> [u8; SHMID_DS_SIZE] {
        // Linux's generic 64-bit shmid64_ds layout used by RV64.
        let mut data = [0; SHMID_DS_SIZE];
        let mode = self.mode | if self.removed { SHM_DEST } else { 0 };
        for (offset, value) in [
            (0, self.key as u32),
            (4, self.uid),
            (8, self.gid),
            (12, self.cuid),
            (16, self.cgid),
            (20, mode),
            (80, self.created_by as u32),
            (84, self.last_pid as u32),
        ] {
            data[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        for (offset, value) in [
            (48, self.bytes as u64),
            (56, self.atime),
            (64, self.dtime),
            (72, self.ctime),
            (88, self.nattch as u64),
        ] {
            data[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
        }
        data
    }
}

struct SegmentTable {
    next_id: i32,
    records: BTreeMap<i32, Segment>,
}

impl SegmentTable {
    fn allocate_id(&mut self) -> AxResult<i32> {
        if self.records.len() >= MAX_SEGMENTS {
            return Err(LinuxError::ENOSPC.into());
        }
        while self.records.contains_key(&self.next_id) {
            self.next_id = self.next_id.checked_add(1).unwrap_or(1);
        }
        let id = self.next_id;
        self.next_id = id.checked_add(1).unwrap_or(1);
        Ok(id)
    }

    fn detach(&mut self, id: i32, pid: i32) {
        let Some(segment) = self.records.get_mut(&id) else {
            return;
        };
        debug_assert!(segment.nattch != 0);
        segment.nattch -= 1;
        segment.dtime = now();
        segment.last_pid = pid;
        if segment.nattch == 0 && segment.removed {
            self.records.remove(&id);
        }
    }
}

#[derive(Clone)]
struct Attachment {
    id: i32,
    writable: bool,
    ranges: Vec<Range<usize>>,
}

/// Attachments belong to an address space. CLONE_VM tasks share this table.
#[derive(Default)]
pub struct AttachmentSet {
    entries: BTreeMap<usize, Attachment>,
    last_owner: i32,
}

impl AttachmentSet {
    pub fn fork(&self, child_pid: i32) -> Self {
        if !self.entries.is_empty() {
            let mut table = SEGMENTS.lock();
            for entry in self.entries.values() {
                if let Some(segment) = table.records.get_mut(&entry.id) {
                    segment.nattch += 1;
                    segment.atime = now();
                    segment.last_pid = child_pid;
                }
            }
        }
        Self {
            entries: self.entries.clone(),
            last_owner: child_pid,
        }
    }

    pub fn record_owner(&mut self, pid: i32) {
        self.last_owner = pid;
    }

    pub fn protect(&self, range: Range<usize>, flags: MappingFlags) -> AxResult {
        if flags.contains(MappingFlags::WRITE)
            && self.entries.values().any(|entry| {
                !entry.writable && entry.ranges.iter().any(|part| overlaps(part, &range))
            })
        {
            return Err(AxError::PermissionDenied);
        }
        Ok(())
    }

    pub fn remove_range(&mut self, removed: Range<usize>, pid: i32) {
        if !self.entries.is_empty() {
            self.remove_range_with(removed, pid, &mut SEGMENTS.lock());
        }
    }

    fn remove_range_with(&mut self, removed: Range<usize>, pid: i32, table: &mut SegmentTable) {
        self.entries.retain(|_, entry| {
            if !entry.ranges.iter().any(|part| overlaps(part, &removed)) {
                return true;
            }
            let mut remaining = Vec::new();
            for part in core::mem::take(&mut entry.ranges) {
                if !overlaps(&part, &removed) {
                    remaining.push(part);
                    continue;
                }
                if part.start < removed.start {
                    remaining.push(part.start..removed.start);
                }
                if removed.end < part.end {
                    remaining.push(removed.end..part.end);
                }
            }
            entry.ranges = remaining;
            if entry.ranges.is_empty() {
                table.detach(entry.id, pid);
                false
            } else {
                true
            }
        });
    }
}

impl Drop for AttachmentSet {
    fn drop(&mut self) {
        if !self.entries.is_empty() {
            let mut table = SEGMENTS.lock();
            for entry in self.entries.values() {
                table.detach(entry.id, self.last_owner);
            }
        }
    }
}

fn overlaps(a: &Range<usize>, b: &Range<usize>) -> bool {
    a.start < b.end && b.start < a.end
}

fn now() -> u64 {
    axhal::time::wall_time_nanos() / 1_000_000_000
}

pub fn shmget(key: i32, bytes: usize, flags: usize) -> AxResult<isize> {
    if flags & !(IPC_CREAT | IPC_EXCL | PERMISSIONS | SHM_NORESERVE) != 0 {
        return Err(AxError::InvalidInput);
    }
    let (cred, pid) = {
        let pcb = current_pcb();
        let guard = pcb.lock();
        (guard.model.cred.clone(), guard.tgid as i32)
    };
    let mut table = SEGMENTS.lock();
    if key != IPC_PRIVATE {
        if let Some((&id, segment)) = table
            .records
            .iter()
            .find(|(_, segment)| !segment.removed && segment.key == key)
        {
            if flags & (IPC_CREAT | IPC_EXCL) == (IPC_CREAT | IPC_EXCL) {
                return Err(AxError::AlreadyExists);
            }
            if bytes > segment.bytes {
                return Err(AxError::InvalidInput);
            }
            let mode = flags as u32;
            segment.check_access(cred, (mode | (mode >> 3) | (mode >> 6)) & 0o7)?;
            return Ok(id as isize);
        }
        if flags & IPC_CREAT == 0 {
            return Err(AxError::NotFound);
        }
    }

    let arena_size = layout::user_mmap_top() - layout::user_mmap_base();
    if bytes == 0 || bytes > arena_size {
        return Err(AxError::InvalidInput);
    }
    let id = table.allocate_id()?;
    let segment = Segment::new(key, bytes, (flags & PERMISSIONS) as u32, cred, pid);
    table.records.insert(id, segment);
    Ok(id as isize)
}

pub fn shmat(id: i32, addr: usize, flags: usize) -> AxResult<isize> {
    if flags & !(SHM_RDONLY | SHM_RND | SHM_REMAP | SHM_EXEC) != 0
        || addr == 0 && flags & SHM_REMAP != 0
    {
        return Err(AxError::InvalidInput);
    }
    let pcb = current_pcb();
    let guard = pcb.lock();
    let pid = guard.tgid as i32;
    let mut attachments = guard.shm_attachments.lock();
    let mut aspace = guard.aspace.lock();
    let mut table = SEGMENTS.lock();
    let segment = table.records.get(&id).ok_or(AxError::InvalidInput)?;
    let length = (segment.bytes + (PAGE_SIZE_4K - 1)) & !(PAGE_SIZE_4K - 1);
    let writable = flags & SHM_RDONLY == 0;
    let executable = flags & SHM_EXEC != 0;
    segment.check_access(
        guard.model.cred.clone(),
        4 | if writable { 2 } else { 0 } | u32::from(executable),
    )?;

    let start = if addr == 0 {
        let limit = VirtAddrRange {
            start: layout::user_mmap_base(),
            end: layout::user_mmap_top(),
        };
        let mut search = limit.start;
        loop {
            let free = aspace
                .find_free_area(search, length, limit)
                .ok_or(AxError::NoMemory)?;
            if !attachments.entries.contains_key(&free.as_usize()) {
                break free;
            }
            // The original base still identifies the partially unmapped segment.
            search = free + PAGE_SIZE_4K;
        }
    } else {
        let aligned = if flags & SHM_RND != 0 {
            addr & !(PAGE_SIZE_4K - 1)
        } else {
            addr
        };
        let range = syscall::user_mapping_range(aligned, length)?;
        // Partial unmap preserves the original address for shmdt. Reusing an
        // attachment's existing base must not hide remaining mappings.
        if attachments.entries.contains_key(&aligned) && flags & SHM_REMAP == 0 {
            return Err(AxError::InvalidInput);
        }
        if flags & SHM_REMAP == 0
            && aspace.find_free_area(range.start, length, range) != Some(range.start)
        {
            return Err(AxError::InvalidInput);
        }
        range.start
    };
    let base = start.as_usize();
    let mut mapping_flags = MappingFlags::USER | MappingFlags::READ;
    if writable {
        mapping_flags |= MappingFlags::WRITE;
    }
    if executable {
        mapping_flags |= MappingFlags::EXECUTE;
    }

    let frames = segment.frames.clone();
    if flags & SHM_REMAP != 0 {
        if attachments
            .entries
            .get(&base)
            .is_some_and(|entry| entry.ranges.iter().any(|part| part.end > base + length))
        {
            return Err(AxError::InvalidInput);
        }
        // Keep this ID live until the new attachment exists, even when
        // replacing the final mapping of a marked-for-removal segment.
        table.records.get_mut(&id).unwrap().nattch += 1;
        if let Err(error) = aspace.unmap(start, length) {
            table.detach(id, pid);
            return Err(error.into());
        }
        attachments.remove_range_with(base..base + length, pid, &mut table);
        if let Err(error) = aspace.map_shared_pages(start, length, mapping_flags, frames) {
            table.detach(id, pid);
            return Err(error.into());
        }
    } else {
        if attachments.entries.contains_key(&base) {
            return Err(AxError::InvalidInput);
        }
        aspace.map_shared_pages(start, length, mapping_flags, frames)?;
        table.records.get_mut(&id).unwrap().nattch += 1;
    }
    let segment = table.records.get_mut(&id).unwrap();
    segment.atime = now();
    segment.last_pid = pid;
    attachments.entries.insert(
        base,
        Attachment {
            id,
            writable,
            ranges: vec![base..base + length],
        },
    );
    attachments.record_owner(pid);
    Ok(base as isize)
}

pub fn shmdt(addr: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let guard = pcb.lock();
    let mut attachments = guard.shm_attachments.lock();
    let entry = attachments
        .entries
        .get(&addr)
        .ok_or(AxError::InvalidInput)?;
    let mut aspace = guard.aspace.lock();
    for part in &entry.ranges {
        aspace.unmap(VirtAddr::from_usize(part.start), part.end - part.start)?;
    }
    let entry = attachments
        .entries
        .remove(&addr)
        .ok_or(AxError::InvalidInput)?;
    let pid = guard.tgid as i32;
    attachments.record_owner(pid);
    SEGMENTS.lock().detach(entry.id, pid);
    Ok(0)
}

pub fn shmctl(id: i32, command: usize, buffer: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let guard = pcb.lock();
    let cred = guard.model.cred.clone();
    match command & !IPC_64 {
        IPC_STAT => {
            let data = {
                let table = SEGMENTS.lock();
                let segment = table.records.get(&id).ok_or(AxError::InvalidInput)?;
                segment.check_access(cred, 4)?;
                segment.stat()
            };
            uaccess::copy_to_user(&mut guard.aspace.lock(), buffer, &data)?;
        }
        IPC_SET => {
            let data = uaccess::copy_from_user(&guard.aspace.lock(), buffer, SHMID_DS_SIZE)?;
            let read_u32 = |offset| {
                u32::from_le_bytes([
                    data[offset],
                    data[offset + 1],
                    data[offset + 2],
                    data[offset + 3],
                ])
            };
            let mut table = SEGMENTS.lock();
            let segment = table.records.get_mut(&id).ok_or(AxError::InvalidInput)?;
            segment.check_owner(cred)?;
            segment.uid = read_u32(4);
            segment.gid = read_u32(8);
            segment.mode = read_u32(20) & PERMISSIONS as u32;
            segment.ctime = now();
        }
        IPC_RMID => {
            let mut table = SEGMENTS.lock();
            let segment = table.records.get_mut(&id).ok_or(AxError::InvalidInput)?;
            segment.check_owner(cred)?;
            if segment.nattch == 0 {
                table.records.remove(&id);
            } else {
                segment.removed = true;
                segment.key = IPC_PRIVATE;
            }
        }
        _ => return Err(AxError::InvalidInput),
    }
    Ok(0)
}
