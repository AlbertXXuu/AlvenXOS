//! Traditional process-associated POSIX advisory byte-range locks.
//! A fork copies descriptors but starts a new owner. CLONE_FILES shares an owner.
use alloc::{collections::{BTreeMap, BTreeSet}, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicUsize, Ordering};

use axerrno::{AxError, AxResult, LinuxError};
use axsync::Mutex;

use crate::process::{FdEntry, O_PATH, O_RDONLY, O_WRONLY};

pub const GET: usize = 5;
pub const SET: usize = 6;
pub const SET_WAIT: usize = 7;
const READ: i16 = 0;
const WRITE: i16 = 1;
const UNLOCK: i16 = 2;
const END: u64 = (i64::MAX as u64) + 1;

#[derive(Clone, Copy)]
struct Lock {
    owner: usize,
    pid: usize,
    kind: i16,
    start: u64,
    end: u64, // exclusive, END means through later file growth
}

impl Lock {
    fn overlaps(&self, other: &Self) -> bool {
        self.start < other.end && other.start < self.end
    }

    fn conflicts(&self, other: &Self) -> bool {
        self.owner != other.owner && (self.kind == WRITE || other.kind == WRITE)
            && self.overlaps(other)
    }
}

#[derive(Clone, Copy)]
struct Request { inode: usize, lock: Lock }

struct Locks {
    files: BTreeMap<usize, Vec<Lock>>,
    waiting: BTreeMap<usize, Request>, // one pending syscall per thread
}

static LOCKS: Mutex<Locks> = Mutex::new(Locks { files: BTreeMap::new(), waiting: BTreeMap::new() });
static CHANGE: AtomicUsize = AtomicUsize::new(0);
static WAIT: axtask::WaitQueue = axtask::WaitQueue::new();

fn wake_waiters() {
    CHANGE.fetch_add(1, Ordering::Release);
    WAIT.notify_all(false);
}

impl Locks {
    fn conflicts(&self, req: Request) -> impl Iterator<Item = &Lock> {
        self.files.get(&req.inode).into_iter().flatten().filter(move |other| req.lock.conflicts(other))
    }

    /// Follow live conflicts, including pending requests on other inodes.
    fn deadlocks(&self, req: Request) -> bool {
        let mut owners: Vec<_> = self.conflicts(req).map(|lock| lock.owner).collect();
        let mut visited = BTreeSet::new();
        while let Some(owner) = owners.pop() {
            if owner == req.lock.owner { return true; }
            if !visited.insert(owner) { continue; }
            for pending in self.waiting.values().filter(|r| r.lock.owner == owner) {
                owners.extend(self.conflicts(*pending).map(|lock| lock.owner));
            }
        }
        false
    }

    /// Subtract this range from the owner's current records, then coalesce
    /// touching intervals of the requested type. Other owners stay intact.
    fn replace(&mut self, req: Request) {
        let mut new = req.lock;
        let records = self.files.entry(req.inode).or_default();
        let mut fragments = Vec::new();
        records.retain(|old| {
            if old.owner != new.owner || !old.overlaps(&new) { return true; }
            if old.start < new.start { fragments.push(Lock { end: new.start, ..*old }); }
            if new.end < old.end { fragments.push(Lock { start: new.end, ..*old }); }
            false
        });
        records.extend(fragments);
        if new.kind != UNLOCK {
            records.retain(|old| {
                if old.owner != new.owner || old.kind != new.kind
                    || old.end < new.start || new.end < old.start { return true; }
                new.start = new.start.min(old.start);
                new.end = new.end.max(old.end);
                false
            });
            records.push(new);
        }
        if records.is_empty() { self.files.remove(&req.inode); }
    }
}

pub fn close_file(owner: usize, inode: usize) {
    let mut state = LOCKS.lock();
    let Some(records) = state.files.get_mut(&inode) else { return };
    let n = records.len();
    records.retain(|r| r.owner != owner);
    let changed = records.len() != n;
    if records.is_empty() { state.files.remove(&inode); }
    drop(state);
    if changed { wake_waiters(); }
}

pub fn close_owner(owner: usize) {
    let mut state = LOCKS.lock();
    let mut changed = false;
    state.waiting.retain(|_, r| r.lock.owner != owner);
    state.files.retain(|_, entries| {
        let n = entries.len();
        entries.retain(|r| r.owner != owner);
        changed |= n != entries.len();
        !entries.is_empty()
    });
    drop(state);
    if changed { wake_waiters(); }
}

fn range(entry: &FdEntry, raw: &[u8]) -> AxResult<(u64, u64)> {
    let whence = i16::from_ne_bytes(raw[2..4].try_into().unwrap());
    let origin = match whence {
        0 => 0,
        1 => *entry.offset.lock(),
        2 => entry.file_metadata().map_or(0, |m| m.size),
        _ => return Err(AxError::InvalidInput),
    };
    let start = i128::from(origin) + i128::from(i64::from_ne_bytes(raw[8..16].try_into().unwrap()));
    let len = i128::from(i64::from_ne_bytes(raw[16..24].try_into().unwrap()));
    if start < 0 { return Err(AxError::InvalidInput); }
    if start >= i128::from(END) { return Err(LinuxError::EOVERFLOW.into()); }
    let (start, end) = match len.cmp(&0) {
        core::cmp::Ordering::Less => (start + len, start),
        core::cmp::Ordering::Equal => (start, i128::from(END)),
        core::cmp::Ordering::Greater => (start, start + len),
    };
    if start < 0 { return Err(AxError::InvalidInput); }
    if end > i128::from(END) { return Err(LinuxError::EOVERFLOW.into()); }
    Ok((start as u64, end as u64))
}

pub fn fcntl(fd: usize, cmd: usize, arg: usize) -> AxResult<isize> {
    let pcb = crate::task::current_pcb();
    let guard = pcb.lock();
    let mut table = guard.fd_table.lock();
    let entry = table.get(fd).cloned().ok_or(AxError::BadFileDescriptor)?;
    if entry.flags & O_PATH != 0 { return Err(AxError::BadFileDescriptor); }
    let mut raw = crate::syscall::read_user_vec(&guard, arg, 32)?;
    let kind = i16::from_ne_bytes(raw[..2].try_into().unwrap());
    let (start, end) = range(&entry, &raw)?;
    if !matches!(kind, READ | WRITE | UNLOCK) || (cmd == GET && kind == UNLOCK) {
        return Err(AxError::InvalidInput);
    }
    if cmd != GET && ((kind == READ && entry.flags & 3 == O_WRONLY)
        || (kind == WRITE && entry.flags & 3 == O_RDONLY)) {
        return Err(AxError::BadFileDescriptor);
    }
    let inode = entry.record_inode().ok_or(AxError::InvalidInput)?;
    let req = Request { inode, lock: Lock { owner: table.record_owner(), pid: guard.tgid, kind, start, end } };
    if cmd == GET {
        // Linux walks an owner's records in ascending file offset order.
        if let Some(lock) = LOCKS.lock().conflicts(req).min_by_key(|r| r.start).copied() {
            raw[..2].copy_from_slice(&lock.kind.to_ne_bytes());
            raw[2..4].copy_from_slice(&0i16.to_ne_bytes()); // SEEK_SET
            raw[8..16].copy_from_slice(&(lock.start as i64).to_ne_bytes());
            let len = if lock.end == END { 0 } else { (lock.end - lock.start) as i64 };
            raw[16..24].copy_from_slice(&len.to_ne_bytes());
            raw[24..28].copy_from_slice(&(lock.pid as i32).to_ne_bytes());
        } else {
            raw[..2].copy_from_slice(&UNLOCK.to_ne_bytes());
        }
        crate::syscall::write_user_bytes(&guard, arg, &raw)?;
        return Ok(0);
    }
    let tid = guard.pid;
    drop(table);
    drop(guard);
    loop {
        let observed = CHANGE.load(Ordering::Acquire);
        let guard = pcb.lock();
        let table = guard.fd_table.lock();
        // A sibling can close/replace the fd while this thread is sleeping.
        if !table.get(fd).is_some_and(|now| Arc::ptr_eq(&entry.offset, &now.offset))
            || table.lock_owner != Some(req.lock.owner) {
            LOCKS.lock().waiting.remove(&tid);
            return Err(AxError::BadFileDescriptor);
        }
        let mut locks = LOCKS.lock();
        locks.waiting.remove(&tid);
        if kind == UNLOCK || locks.conflicts(req).next().is_none() {
            locks.replace(req);
            drop(locks);
            drop(table);
            drop(guard);
            wake_waiters();
            return Ok(0);
        }
        if cmd != SET_WAIT { return Err(AxError::WouldBlock); }
        if locks.deadlocks(req) { return Err(LinuxError::EDEADLK.into()); }
        locks.waiting.insert(tid, req);
        drop(locks);
        drop(table);
        drop(guard);
        if let Err(e) = crate::syscall::wait_for_io(&WAIT, &CHANGE, observed) {
            LOCKS.lock().waiting.remove(&tid);
            return Err(e);
        }
    }
}
