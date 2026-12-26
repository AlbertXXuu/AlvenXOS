//! System V semaphore sets and the shared undo lists used by CLONE_SYSVSEM.

use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt::Write;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};

use axerrno::{AxError, AxResult, LinuxError};
use axstd::sync::Mutex;

use crate::cred::Cred;
use crate::{process, task, uaccess};

const SEMVMX: i32 = 32767;
const SLOT_MASK: u16 = 0x7fff;
const IPC_CREAT: usize = 0o1000;
const IPC_EXCL: usize = 0o2000;
const IPC_NOWAIT: u16 = 0o4000;
const SEM_UNDO: u16 = 0x1000;

#[derive(Clone, Copy)]
struct Limits {
    per_set: usize,
    total: usize,
    per_call: usize,
    sets: usize,
}

pub(crate) struct Table {
    limits: Limits,
    sets: BTreeMap<u16, Set>,
    sequence: u16,
    next_slot: u16,
    total: usize,
    // (semid, semnum, undo-list identity) -> adjustment on last owner's exit.
    undo: BTreeMap<(i32, u16, usize), i32>,
}

impl Default for Table {
    fn default() -> Self {
        Self {
            limits: Limits {
                per_set: 250,
                total: 32000,
                per_call: 500,
                sets: 128,
            },
            sets: BTreeMap::new(),
            sequence: 0,
            next_slot: 0,
            total: 0,
            undo: BTreeMap::new(),
        }
    }
}

struct Completion {
    status: Mutex<Option<AxResult<()>>>,
    done: AtomicBool,
    queue: Arc<axtask::WaitQueue>,
}

impl Completion {
    fn finish(&self, result: AxResult<()>) {
        *self.status.lock() = Some(result);
        self.done.store(true, Ordering::Release);
        self.queue.notify_all(false);
    }
}

#[derive(Clone, Default)]
struct Semaphore {
    value: i32,
    pid: i32,
}

struct Set {
    id: i32,
    key: i32,
    uid: u32,
    gid: u32,
    cuid: u32,
    cgid: u32,
    mode: u32,
    otime: u64,
    ctime: u64,
    sems: Vec<Semaphore>,
    waiting: VecDeque<Waiting>,
}

impl Set {
    fn check_access(&self, c: &Cred, needed: u32) -> AxResult<()> {
        let shift = if c.euid == self.uid || c.euid == self.cuid {
            6
        } else if c.egid == self.gid
            || c.egid == self.cgid
            || c.groups.binary_search(&self.gid).is_ok()
            || c.groups.binary_search(&self.cgid).is_ok()
        {
            3
        } else {
            0
        };
        if !c.is_root() && (self.mode >> shift) & needed != needed {
            return Err(AxError::PermissionDenied);
        }
        Ok(())
    }

    fn owner(&self, c: &Cred) -> AxResult<()> {
        if c.is_root() || c.euid == self.uid || c.euid == self.cuid {
            Ok(())
        } else {
            Err(LinuxError::EPERM.into())
        }
    }

    fn stat(&self) -> [u8; 88] {
        let mut bytes = [0; 88];
        for (i, v) in [
            self.key as u32,
            self.uid,
            self.gid,
            self.cuid,
            self.cgid,
            self.mode,
        ]
        .into_iter()
        .enumerate()
        {
            bytes[4 * i..4 * i + 4].copy_from_slice(&v.to_le_bytes());
        }
        bytes[24..26].copy_from_slice(&((self.id >> 15) as u16).to_le_bytes());
        for (i, v) in [self.otime, self.ctime, self.sems.len() as u64]
            .into_iter()
            .enumerate()
        {
            bytes[48 + i * 8..56 + i * 8].copy_from_slice(&v.to_le_bytes());
        }
        bytes
    }
}

fn now() -> u64 {
    axhal::time::wall_time_nanos() / 1_000_000_000
}

fn get_set(table: &mut Table, id: i32) -> AxResult<&mut Set> {
    table
        .sets
        .get_mut(&((id as u16) & SLOT_MASK))
        .filter(|set| set.id == id)
        .ok_or(AxError::InvalidInput)
}

fn user_bytes(ptr: usize, len: usize) -> AxResult<Vec<u8>> {
    let pcb = task::current_pcb();
    uaccess::copy_from_user(&pcb.lock().aspace.lock(), ptr, len)
}

fn put_user(ptr: usize, data: &[u8]) -> AxResult<isize> {
    let pcb = task::current_pcb();
    uaccess::copy_to_user(&mut pcb.lock().aspace.lock(), ptr, data)?;
    Ok(0)
}

pub fn semget(ns: &Arc<crate::ipc::Namespace>, key: i32, n: i32, flags: usize) -> AxResult<isize> {
    let cred = task::current_pcb().lock().model.cred.clone();
    let mut table = ns.sem.lock();
    if n < 0 || n as usize > table.limits.per_set {
        return Err(AxError::InvalidInput);
    }
    let count = n as usize;
    if key != 0 {
        if let Some(set) = table.sets.values().find(|s| s.key == key) {
            if flags & (IPC_CREAT | IPC_EXCL) == IPC_CREAT | IPC_EXCL {
                return Err(AxError::AlreadyExists);
            }
            if count > set.sems.len() {
                return Err(AxError::InvalidInput);
            }
            set.check_access(&cred, ((flags | flags >> 3 | flags >> 6) & 7) as u32)?;
            return Ok(set.id as isize);
        }
        if flags & IPC_CREAT == 0 {
            return Err(AxError::NotFound);
        }
    }
    if count == 0 {
        return Err(AxError::InvalidInput);
    }
    if table.sets.len() >= table.limits.sets
        || table.total.saturating_add(count) > table.limits.total
    {
        return Err(LinuxError::ENOSPC.into());
    }
    let mut sems = Vec::new();
    sems.try_reserve_exact(count)
        .map_err(|_| AxError::NoMemory)?;
    sems.resize(count, Semaphore::default());
    // Linux exposes the array slot through SEM_STAT, and distinguishes reused
    // slots by generation. Advance cyclically even when earlier slots are free.
    let (slot, id) = loop {
        let slot = table.next_slot;
        let sequence = table.sequence;
        table.next_slot = (slot + 1) & SLOT_MASK;
        if table.next_slot == 0 {
            table.sequence = sequence.wrapping_add(1);
        }
        if !table.sets.contains_key(&slot) {
            break (slot, (i32::from(sequence) << 15) | i32::from(slot));
        }
    };
    table.total += count;
    table.sets.insert(
        slot,
        Set {
            id,
            key,
            uid: cred.euid,
            gid: cred.egid,
            cuid: cred.euid,
            cgid: cred.egid,
            mode: flags as u32 & 0o777,
            ctime: now(),
            otime: 0,
            sems,
            waiting: VecDeque::new(),
        },
    );
    Ok(id as isize)
}

static NEXT_OWNER: AtomicUsize = AtomicUsize::new(1);

pub struct UndoOwner {
    namespace: Arc<crate::ipc::Namespace>,
    id: usize,
    last_pid: AtomicI32,
}

impl UndoOwner {
    pub fn new(namespace: Arc<crate::ipc::Namespace>) -> Self {
        Self {
            namespace,
            id: NEXT_OWNER.fetch_add(1, Ordering::Relaxed),
            last_pid: AtomicI32::new(0),
        }
    }
}

impl UndoOwner {
    pub fn exiting(&self, tgid: usize) {
        self.last_pid.store(tgid as i32, Ordering::Relaxed);
    }
}

impl Drop for UndoOwner {
    fn drop(&mut self) {
        let mut table = self.namespace.sem.lock();
        let pid = self.last_pid.load(Ordering::Relaxed);
        let mut changed = BTreeSet::new();
        let Table { sets, undo, .. } = &mut *table;
        // Undo is applied only when the last task sharing this list exits.
        undo.retain(|&(id, num, owner), delta| {
            if owner != self.id {
                return true;
            }
            if let Some(set) = sets
                .get_mut(&((id as u16) & SLOT_MASK))
                .filter(|s| s.id == id)
            {
                let sem = &mut set.sems[num as usize];
                sem.value = (sem.value + *delta).clamp(0, SEMVMX);
                sem.pid = pid;
                set.otime = now();
                changed.insert(id);
            }
            false
        });
        for id in changed {
            grant_waiters(&mut table, id);
        }
    }
}

const IPC_RMID: usize = 0;
const IPC_SET: usize = 1;
const IPC_STAT: usize = 2;
const IPC_INFO: usize = 3;
const GETPID: usize = 11;
const GETVAL: usize = 12;
const GETALL: usize = 13;
const GETNCNT: usize = 14;
const GETZCNT: usize = 15;
const SETVAL: usize = 16;
const SETALL: usize = 17;
const SEM_STAT: usize = 18;
const SEM_INFO: usize = 19;
const SEM_STAT_ANY: usize = 20;

pub fn semctl(
    ns: &Arc<crate::ipc::Namespace>,
    id: i32,
    num: i32,
    command: usize,
    arg: usize,
) -> AxResult<isize> {
    let g = task::current_pcb();
    let (cred, pid) = {
        let p = g.lock();
        (p.model.cred.clone(), p.tgid as i32)
    };
    let cmd = command & !0x100;
    if id < 0 {
        return Err(AxError::InvalidInput);
    }
    let mut table = ns.sem.lock();
    if cmd == IPC_INFO || cmd == SEM_INFO {
        let lim = table.limits;
        let usage = cmd == SEM_INFO;
        let fields = [
            lim.total,
            lim.sets,
            lim.total,
            lim.total,
            lim.per_set,
            lim.per_call,
            lim.per_call,
            if usage { table.sets.len() } else { 20 },
            SEMVMX as usize,
            if usage { table.total } else { SEMVMX as usize },
        ];
        let highest = table.sets.keys().next_back().copied().unwrap_or(0);
        drop(table);
        let mut info = [0; 40];
        for (i, field) in fields.into_iter().enumerate() {
            info[4 * i..4 * i + 4].copy_from_slice(&(field as i32).to_le_bytes());
        }
        put_user(arg, &info)?;
        return Ok(highest as isize);
    }
    let set = if cmd == SEM_STAT || cmd == SEM_STAT_ANY {
        let slot = u16::try_from(id).map_err(|_| AxError::InvalidInput)?;
        table.sets.get_mut(&slot).ok_or(AxError::InvalidInput)?
    } else {
        get_set(&mut table, id)?
    };
    match cmd {
        IPC_RMID => {
            set.owner(&cred)?;
            let removed = table.sets.remove(&((id as u16) & SLOT_MASK)).unwrap();
            table.total -= removed.sems.len();
            table.undo.retain(|&(sid, _, _), _| sid != id);
            for waiter in removed.waiting {
                waiter.completion.finish(Err(LinuxError::EIDRM.into()));
            }
            Ok(0)
        }
        IPC_STAT | SEM_STAT | SEM_STAT_ANY => {
            if cmd != SEM_STAT_ANY {
                set.check_access(&cred, 4)?;
            }
            let data = set.stat();
            let result = if cmd == IPC_STAT { 0 } else { set.id };
            drop(table);
            put_user(arg, &data)?;
            Ok(result as isize)
        }
        IPC_SET => {
            set.owner(&cred)?;
            drop(table);
            let data = user_bytes(arg, 88)?;
            let mut table = ns.sem.lock();
            let set = get_set(&mut table, id)?;
            set.owner(&cred)?;
            let uid = u32::from_le_bytes(data[4..8].try_into().unwrap());
            let gid = u32::from_le_bytes(data[8..12].try_into().unwrap());
            if uid == u32::MAX || gid == u32::MAX {
                return Err(AxError::InvalidInput);
            }
            set.uid = uid;
            set.gid = gid;
            set.mode = u32::from_le_bytes(data[20..24].try_into().unwrap()) & 0o777;
            set.ctime = now();
            Ok(0)
        }
        GETALL => {
            set.check_access(&cred, 4)?;
            let data: Vec<_> = set
                .sems
                .iter()
                .flat_map(|s| (s.value as u16).to_le_bytes())
                .collect();
            drop(table);
            put_user(arg, &data)
        }
        SETALL => {
            set.check_access(&cred, 2)?;
            let count = set.sems.len();
            drop(table);
            let bytes = user_bytes(arg, 2 * count)?;
            let values: Vec<_> = bytes
                .chunks_exact(2)
                .map(|b| i32::from(u16::from_le_bytes([b[0], b[1]])))
                .collect();
            if values.iter().any(|&v| v > SEMVMX) {
                return Err(LinuxError::ERANGE.into());
            }
            let mut table = ns.sem.lock();
            let set = get_set(&mut table, id)?;
            set.check_access(&cred, 2)?;
            for (sem, value) in set.sems.iter_mut().zip(values) {
                sem.value = value;
                sem.pid = pid;
            }
            set.ctime = now();
            table.undo.retain(|&(sid, _, _), _| sid != id);
            grant_waiters(&mut table, id);
            Ok(0)
        }
        GETPID | GETVAL | GETNCNT | GETZCNT | SETVAL => {
            set.check_access(&cred, if cmd == SETVAL { 2 } else { 4 })?;
            let sem = set
                .sems
                .get_mut(num as usize)
                .ok_or(AxError::InvalidInput)?;
            match cmd {
                GETPID => Ok(sem.pid as isize),
                GETVAL => Ok(sem.value as isize),
                GETNCNT | GETZCNT => Ok(set
                    .waiting
                    .iter()
                    .filter(|w| {
                        i32::from(w.blocked.num) == num && w.blocked.zero == (cmd == GETZCNT)
                    })
                    .count() as isize),
                _ => {
                    let value = arg as i32;
                    if !(0..=SEMVMX).contains(&value) {
                        return Err(LinuxError::ERANGE.into());
                    }
                    sem.value = value;
                    sem.pid = pid;
                    set.ctime = now();
                    table
                        .undo
                        .retain(|&(sid, n, _), _| sid != id || i32::from(n) != num);
                    grant_waiters(&mut table, id);
                    Ok(0)
                }
            }
        }
        _ => Err(AxError::InvalidInput),
    }
}

#[derive(Clone, Copy)]
struct Op {
    num: u16,
    delta: i16,
    flags: u16,
}

struct Blocked {
    num: u16,
    zero: bool,
}
struct Waiting {
    ops: Vec<Op>,
    pid: i32,
    owner: usize,
    blocked: Blocked,
    completion: Arc<Completion>,
}

/// Complete eligible requests while the publishing operation still holds the
/// set lock, before a later caller can consume the newly available resources.
fn grant_waiters(table: &mut Table, id: i32) {
    let mut pending = core::mem::take(
        &mut table
            .sets
            .get_mut(&((id as u16) & SLOT_MASK))
            .unwrap()
            .waiting,
    );
    let mut index = 0;
    while index < pending.len() {
        let w = &mut pending[index];
        match apply(table, id, &w.ops, w.pid, w.owner) {
            Ok(Some(blocked)) => {
                w.blocked = blocked;
                index += 1;
            }
            result => {
                let w = pending.remove(index).unwrap();
                // A granted modifying operation can enable an earlier waiter.
                if result.is_ok() && w.ops.iter().any(|o| o.delta != 0) {
                    index = 0;
                }
                w.completion.finish(result.map(|_| ()));
            }
        }
    }
    table
        .sets
        .get_mut(&((id as u16) & SLOT_MASK))
        .unwrap()
        .waiting = pending;
}

fn apply(
    table: &mut Table,
    id: i32,
    ops: &[Op],
    pid: i32,
    owner: usize,
) -> AxResult<Option<Blocked>> {
    let Table { sets, undo, .. } = table;
    let set = sets
        .get_mut(&((id as u16) & SLOT_MASK))
        .filter(|s| s.id == id)
        .ok_or(LinuxError::EIDRM)?;
    // Stage all values and undo deltas; repeated semnums see earlier operations
    // in this array. A blocked operation or error leaves the entire set intact.
    let mut staged = BTreeMap::new();
    for op in ops {
        let sem = &set.sems[usize::from(op.num)];
        let (value, adjustment) = staged.entry(op.num).or_insert((
            sem.value,
            undo.get(&(id, op.num, owner)).copied().unwrap_or(0),
        ));
        let next = *value + i32::from(op.delta);
        if (op.delta == 0 && *value != 0) || next < 0 {
            if op.flags & IPC_NOWAIT != 0 {
                return Err(AxError::WouldBlock);
            }
            return Ok(Some(Blocked {
                num: op.num,
                zero: op.delta == 0,
            }));
        }
        if next > SEMVMX {
            return Err(LinuxError::ERANGE.into());
        }
        if op.flags & SEM_UNDO != 0 {
            *adjustment -= i32::from(op.delta);
            if !(-SEMVMX - 1..=SEMVMX).contains(adjustment) {
                return Err(LinuxError::ERANGE.into());
            }
        }
        *value = next;
    }
    for (num, (value, adjustment)) in staged {
        let sem = &mut set.sems[usize::from(num)];
        sem.value = value;
        sem.pid = pid;
        let key = (id, num, owner);
        if adjustment != 0 {
            undo.insert(key, adjustment);
        } else {
            undo.remove(&key);
        }
    }
    set.otime = now();
    Ok(None)
}

pub fn semop(
    ns: &Arc<crate::ipc::Namespace>,
    id: i32,
    ptr: usize,
    n: usize,
    timeout: usize,
) -> AxResult<isize> {
    if id < 0 || n == 0 {
        return Err(AxError::InvalidInput);
    }
    if n > ns.sem.lock().limits.per_call {
        return Err(LinuxError::E2BIG.into());
    }
    let deadline = if timeout == 0 {
        None
    } else {
        Some(axhal::time::monotonic_time().saturating_add(crate::syscall::read_timespec(timeout)?))
    };
    let bytes = user_bytes(ptr, n.checked_mul(6).ok_or(AxError::InvalidInput)?)?;
    let ops: Vec<_> = bytes
        .chunks_exact(6)
        .map(|b| Op {
            num: u16::from_le_bytes([b[0], b[1]]),
            delta: i16::from_le_bytes([b[2], b[3]]),
            flags: u16::from_le_bytes([b[4], b[5]]),
        })
        .collect();
    let task = task::current_pcb();
    let (pid, cred, owner, pending, task_ref) = {
        let mut g = task.lock();
        let owner = if ops.iter().any(|op| op.flags & SEM_UNDO != 0) {
            g.sem_undo
                .get_or_insert_with(|| Arc::new(UndoOwner::new(ns.clone())))
                .id
        } else {
            0
        };
        (
            g.tgid as i32,
            g.model.cred.clone(),
            owner,
            g.pending_signals.clone(),
            g.model.task_ref.clone(),
        )
    };
    let mut table = ns.sem.lock();
    let set = get_set(&mut table, id)?;
    if ops.iter().any(|o| usize::from(o.num) >= set.sems.len()) {
        return Err(LinuxError::EFBIG.into());
    }
    set.check_access(
        &cred,
        if ops.iter().any(|o| o.delta != 0) {
            2
        } else {
            4
        },
    )?;
    let Some(blocked) = apply(&mut table, id, &ops, pid, owner)? else {
        if ops.iter().any(|o| o.delta != 0) {
            grant_waiters(&mut table, id);
        }
        return Ok(0);
    };
    let completion = Arc::new(Completion {
        status: Mutex::new(None),
        done: AtomicBool::new(false),
        queue: Arc::new(axtask::WaitQueue::new()),
    });
    get_set(&mut table, id)?.waiting.push_back(Waiting {
        ops,
        pid,
        owner,
        blocked,
        completion: completion.clone(),
    });
    drop(table);

    let interrupted = Arc::new(AtomicBool::new(false));
    loop {
        interrupted.store(false, Ordering::Release);
        pending.lock().io_sleep = Some(process::IoSleep {
            queue: completion.queue.clone(),
            task: task_ref.clone(),
            interrupted: interrupted.clone(),
        });
        let has_signal =
            || task::pending_group_exit_code().is_some() || task::has_interrupting_signal();
        if !has_signal() {
            let waiting =
                || !completion.done.load(Ordering::Acquire) && !interrupted.load(Ordering::Acquire);
            match deadline {
                Some(end) => {
                    completion.queue.wait_timeout_if(
                        end.saturating_sub(axhal::time::monotonic_time()),
                        waiting,
                    );
                }
                None => completion.queue.wait_if(waiting),
            }
        }
        pending.lock().io_sleep = None;
        let signal = has_signal();
        let mut table = ns.sem.lock();
        if let Some(result) = completion.status.lock().take() {
            return result.map(|_| 0);
        }
        let timeout = deadline.is_some_and(|end| axhal::time::monotonic_time() >= end);
        if signal || timeout {
            get_set(&mut table, id)?
                .waiting
                .retain(|w| !Arc::ptr_eq(&w.completion, &completion));
            return Err(if signal {
                LinuxError::EINTR.into()
            } else {
                AxError::WouldBlock
            });
        }
    }
}

pub fn limits_text(ns: &crate::ipc::Namespace) -> String {
    let lim = ns.sem.lock().limits;
    alloc::format!(
        "{}\t{}\t{}\t{}\n",
        lim.per_set,
        lim.total,
        lim.per_call,
        lim.sets
    )
}

pub fn set_limits(ns: &crate::ipc::Namespace, bytes: &[u8]) -> AxResult<()> {
    let text = core::str::from_utf8(bytes).map_err(|_| AxError::InvalidInput)?;
    let mut table = ns.sem.lock();
    let l = table.limits;
    let mut values = [l.per_set, l.total, l.per_call, l.sets];
    let mut n = 0;
    for word in text.split_ascii_whitespace() {
        if n == 4 {
            return Err(AxError::InvalidInput);
        }
        values[n] = word.parse::<u32>().map_err(|_| AxError::InvalidInput)? as usize;
        n += 1;
    }
    if n == 0
        || values.iter().any(|&v| v == 0 || v > i32::MAX as usize)
        || values[0] > 65536
        || values[3] > 32768
    {
        return Err(AxError::InvalidInput);
    }
    table.limits = Limits {
        per_set: values[0],
        total: values[1],
        per_call: values[2],
        sets: values[3],
    };
    Ok(())
}

pub fn proc_table(ns: &crate::ipc::Namespace) -> String {
    let table = ns.sem.lock();
    let mut text = String::from(
        "       key      semid perms      nsems   uid   gid  cuid  cgid      otime      ctime\n",
    );
    for s in table.sets.values() {
        writeln!(
            text,
            "{:10} {:10} {:5o} {:10} {:5} {:5} {:5} {:5} {:10} {:10}",
            s.key,
            s.id,
            s.mode,
            s.sems.len(),
            s.uid,
            s.gid,
            s.cuid,
            s.cgid,
            s.otime,
            s.ctime
        )
        .unwrap();
    }
    text
}
