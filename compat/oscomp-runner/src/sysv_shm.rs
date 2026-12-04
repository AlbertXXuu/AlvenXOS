//! System V shared memory for the Linux user ABI.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use core::fmt::Write;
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
use crate::syscall;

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
const SLOT_MASK: i32 = 0x7fff;
const IPC_INFO: usize = 3;
const SHM_LOCK: usize = 11;
const SHM_UNLOCK: usize = 12;
const SHM_STAT: usize = 13;
const SHM_INFO: usize = 14;
const SHM_STAT_ANY: usize = 15;
const SHM_LOCKED: u32 = 0o2000;
const SHM_HUGETLB: usize = 0o4000;
const SHMID_DS_SIZE: usize = 112;

impl Default for SegmentTable {fn default() -> Self { Self {
    next_id: 1,
    by_slot: BTreeMap::new(),
    reserved_pages: 0,
    max_ids: 4096,
    max_bytes: None,
    max_pages: usize::MAX / PAGE_SIZE_4K,
    records: BTreeMap::new(),
} } }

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
    locked_by: Option<u32>,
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
            locked_by: None,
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

    fn mode_with_status(&self) -> u32 {
        self.mode | if self.removed { SHM_DEST } else { 0 }
            | if self.locked_by.is_some() { SHM_LOCKED } else { 0 }
    }

    fn stat(&self, id: i32) -> [u8; SHMID_DS_SIZE] {
        // Linux's generic 64-bit shmid64_ds layout used by RV64.
        let mut data = [0; SHMID_DS_SIZE];
        let mode = self.mode_with_status();
        data[24..26].copy_from_slice(&((id >> 15) as u16).to_le_bytes());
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

pub(crate) struct SegmentTable {
    next_id: i32,
    by_slot: BTreeMap<i32, i32>,
    reserved_pages: usize,
    max_ids: usize,
    max_bytes: Option<usize>,
    max_pages: usize,
    records: BTreeMap<i32, Segment>,
}

impl SegmentTable {
    fn max_segment_bytes(&self) -> usize {
        self.max_bytes.unwrap_or_else(|| layout::user_mmap_top() - layout::user_mmap_base())
    }

    fn remove(&mut self, id: i32) {
        if let Some(segment) = self.records.remove(&id) {
            self.reserved_pages -= segment.bytes.div_ceil(PAGE_SIZE_4K);
            self.by_slot.remove(&(id & SLOT_MASK));
        }
    }

    fn allocate_id(&mut self) -> AxResult<i32> {
        if self.records.len() >= self.max_ids {
            return Err(LinuxError::ENOSPC.into());
        }
        while self.by_slot.contains_key(&(self.next_id & SLOT_MASK)) {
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
            self.remove(id);
        }
    }
}

#[derive(Clone)]
struct Attachment {
    namespace: Arc<crate::ipc::Namespace>,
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
        for entry in self.entries.values() {
            let mut table = entry.namespace.shm.lock();
            if let Some(segment) = table.records.get_mut(&entry.id) {
                segment.nattch += 1;
                segment.atime = now();
                segment.last_pid = child_pid;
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

    pub fn overlaps(&self, range: Range<usize>) -> bool {
        self.entries
            .values()
            .any(|entry| entry.ranges.iter().any(|part| overlaps(part, &range)))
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
                entry.namespace.shm.lock().detach(entry.id, pid);
                false
            } else {
                true
            }
        });
    }
}

impl Drop for AttachmentSet {
    fn drop(&mut self) {
        for entry in self.entries.values() {
            entry.namespace.shm.lock().detach(entry.id, self.last_owner);
        }
    }
}

fn overlaps(a: &Range<usize>, b: &Range<usize>) -> bool {
    a.start < b.end && b.start < a.end
}

fn now() -> u64 {
    axhal::time::wall_time_nanos() / 1_000_000_000
}

pub fn shmget(ns: &crate::ipc::Namespace, key: i32, bytes: usize, flags: usize) -> AxResult<isize> {
    if flags & !(IPC_CREAT | IPC_EXCL | PERMISSIONS | SHM_NORESERVE | SHM_HUGETLB | (0x3f << 26)) != 0 {
        return Err(AxError::InvalidInput);
    }
    let (cred, pid) = {
        let pcb = current_pcb();
        let guard = pcb.lock();
        (guard.model.cred.clone(), guard.tgid as i32)
    };
    let mut table = ns.shm.lock();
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

    if bytes == 0 || bytes > table.max_segment_bytes() || bytes.checked_add(PAGE_SIZE_4K - 1).is_none() {
        return Err(AxError::InvalidInput);
    }
    if flags & SHM_HUGETLB != 0 {
        // No huge-page size is registered on this platform. Linux validates the
        // requested hstate before charging a pool or checking the caller.
        return Err(AxError::InvalidInput);
    }
    let pages = bytes.div_ceil(PAGE_SIZE_4K);
    if pages > table.max_pages.saturating_sub(table.reserved_pages) {
        return Err(LinuxError::ENOSPC.into());
    }
    let id = table.allocate_id()?;
    table.by_slot.insert(id & SLOT_MASK, id);
    table.reserved_pages += pages;
    let segment = Segment::new(key, bytes, (flags & PERMISSIONS) as u32, cred, pid);
    table.records.insert(id, segment);
    Ok(id as isize)
}

pub fn shmat(ns: &Arc<crate::ipc::Namespace>, id: i32, addr: usize, flags: usize) -> AxResult<isize> {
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
    let mut table = ns.shm.lock();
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
    if !aspace.future_lock_fits(length, || syscall::memory_lock_limit(&guard)) {
        return Err(LinuxError::EAGAIN.into());
    }
    let base = start.as_usize();
    let mut mapping_flags = MappingFlags::USER | MappingFlags::READ;
    if writable {
        mapping_flags |= MappingFlags::WRITE;
    }
    if executable {
        mapping_flags |= MappingFlags::EXECUTE;
    }

    let frames = segment.frames.clone();
    if attachments.entries.get(&base).is_some_and(|entry| flags & SHM_REMAP == 0 ||
        entry.ranges.iter().any(|part| part.end > base + length)) {
        return Err(AxError::InvalidInput);
    }
    // Pin the new segment while replacing mappings. Old mappings may belong
    // to a different namespace, so release its table before detaching them.
    table.records.get_mut(&id).unwrap().nattch += 1;
    drop(table);
    if flags & SHM_REMAP != 0 {
        if let Err(error) = aspace.unmap(start, length) {
            ns.shm.lock().detach(id, pid);
            return Err(error.into());
        }
        attachments.remove_range(base..base + length, pid);
    }
    if let Err(error) = aspace.map_shared_pages(start, length, mapping_flags, frames) {
        ns.shm.lock().detach(id,pid);
        return Err(error.into());
    }
    let mut table = ns.shm.lock();
    let segment = table.records.get_mut(&id).unwrap();
    segment.atime = now();
    segment.last_pid = pid;
    attachments.entries.insert(
        base,
        Attachment {
            namespace: ns.clone(),
            id,
            writable,
            ranges: vec![base..base + length],
        },
    );
    attachments.record_owner(pid);
    drop(table);
    aspace.apply_future_lock(VirtAddrRange::from_start_size(start, length));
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
    entry.namespace.shm.lock().detach(entry.id, pid);
    Ok(0)
}

pub fn shmctl(ns: &crate::ipc::Namespace, id: i32, command: usize, buffer: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let guard = pcb.lock();
    let cred = guard.model.cred.clone();
    match command & !IPC_64 {
        IPC_INFO | SHM_INFO => {
            let table = ns.shm.lock();
            let highest = table.by_slot.last_key_value().map_or(0, |(&slot, _)| slot);
            let data = if command & !IPC_64 == IPC_INFO {
                [table.max_segment_bytes(), 1, table.max_ids, table.max_ids, table.max_pages, 0, 0, 0, 0].to_vec()
            } else {
                let resident = table.records.values().map(|segment| segment.frames.resident_pages()).sum();
                vec![table.records.len(), table.reserved_pages, resident, 0, 0, 0]
            };
            drop(table);
            let bytes: Vec<_> = data.iter().flat_map(|n| n.to_le_bytes()).collect();
            syscall::write_user_bytes(&guard, buffer, &bytes)?;
            return Ok(highest as isize);
        }
        IPC_STAT | SHM_STAT | SHM_STAT_ANY => {
            let table = ns.shm.lock();
            let op = command & !IPC_64;
            let actual = if op == IPC_STAT { id } else {
                *table.by_slot.get(&id).ok_or(AxError::InvalidInput)?
            };
            let segment = table.records.get(&actual).ok_or(AxError::InvalidInput)?;
            if op != SHM_STAT_ANY { segment.check_access(cred, 4)?; }
            let data = segment.stat(actual);
            drop(table);
            syscall::write_user_bytes(&guard, buffer, &data)?;
            return Ok(if op == IPC_STAT { 0 } else { actual as isize });
        }
        SHM_LOCK | SHM_UNLOCK => {
            let limit = guard.model.rlimits.lock().get(crate::cred::RLIMIT_MEMLOCK).unwrap().cur;
            let mut table = ns.shm.lock();
            let segment = table.records.get(&id).ok_or(AxError::InvalidInput)?;
            segment.check_owner(cred.clone())?;
            if command & !IPC_64 == SHM_UNLOCK {
                table.records.get_mut(&id).unwrap().locked_by = None;
            } else if segment.locked_by.is_none() {
                if !cred.is_root() {
                    if limit == 0 { return Err(LinuxError::EPERM.into()); }
                    let held: usize = table.records.values().filter(|s| s.locked_by == Some(cred.uid))
                        .map(|s| s.bytes.div_ceil(PAGE_SIZE_4K)).sum();
                    if held.saturating_add(segment.bytes.div_ceil(PAGE_SIZE_4K)) as u64 > limit / PAGE_SIZE_4K as u64 {
                        return Err(AxError::NoMemory);
                    }
                }
                // SharedPages keeps all faulted frames resident; there is no swap backend.
                table.records.get_mut(&id).unwrap().locked_by = Some(cred.uid);
            }
        }
        IPC_SET => {
            let data = syscall::read_user_vec(&guard, buffer, SHMID_DS_SIZE)?;
            let read_u32 = |offset| {
                u32::from_le_bytes([
                    data[offset],
                    data[offset + 1],
                    data[offset + 2],
                    data[offset + 3],
                ])
            };
            let mut table = ns.shm.lock();
            let segment = table.records.get_mut(&id).ok_or(AxError::InvalidInput)?;
            segment.check_owner(cred)?;
            segment.uid = read_u32(4);
            segment.gid = read_u32(8);
            segment.mode = read_u32(20) & PERMISSIONS as u32;
            segment.ctime = now();
        }
        IPC_RMID => {
            let mut table = ns.shm.lock();
            let segment = table.records.get_mut(&id).ok_or(AxError::InvalidInput)?;
            segment.check_owner(cred)?;
            if segment.nattch == 0 {
                table.remove(id);
            } else {
                segment.removed = true;
                segment.key = IPC_PRIVATE;
            }
        }
        _ => return Err(AxError::InvalidInput),
    }
    Ok(0)
}

pub fn is_sysctl(path: &str) -> bool {
    matches!(path, "/proc/sys/kernel/shmmax" | "/proc/sys/kernel/shmall" | "/proc/sys/kernel/shmmni")
}

pub fn write_sysctl(ns: &crate::ipc::Namespace, path: &str, bytes: &[u8]) -> AxResult {
    let value: usize = core::str::from_utf8(bytes).ok().and_then(|s| s.trim().parse().ok())
        .ok_or(AxError::InvalidInput)?;
    let mut table = ns.shm.lock();
    match path {
        "/proc/sys/kernel/shmmax" => table.max_bytes = Some(value),
        "/proc/sys/kernel/shmall" => table.max_pages = value,
        "/proc/sys/kernel/shmmni" if (1..=SLOT_MASK as usize + 1).contains(&value) => table.max_ids = value,
        _ => return Err(AxError::InvalidInput),
    }
    Ok(())
}

pub fn proc_content(ns: &crate::ipc::Namespace, path: &str) -> Option<Vec<u8>> {
    if !is_sysctl(path) && path != "/proc/sysvipc/shm" { return None; }
    let table = ns.shm.lock();
    let number = match path {
        "/proc/sys/kernel/shmmax" => Some(table.max_segment_bytes()),
        "/proc/sys/kernel/shmall" => Some(table.max_pages),
        "/proc/sys/kernel/shmmni" => Some(table.max_ids),
        _ => None,
    };
    if let Some(value) = number { return Some(alloc::format!("{value}\n").into_bytes()); }
    let mut out = String::from("       key      shmid perms                  size  cpid  lpid nattch   uid   gid  cuid  cgid      atime      dtime      ctime                   rss                  swap\n");
    for (&id, s) in &table.records {
        let _ = writeln!(out, "{:10} {:10} {:5o} {:21} {:5} {:5} {:6} {:5} {:5} {:5} {:5} {:10} {:10} {:10} {:21} {:21}",
            s.key, id, s.mode_with_status(), s.bytes, s.created_by, s.last_pid, s.nattch,
            s.uid, s.gid, s.cuid, s.cgid, s.atime, s.dtime, s.ctime, s.frames.resident_pages() * PAGE_SIZE_4K, 0);
    }
    Some(out.into_bytes())
}
