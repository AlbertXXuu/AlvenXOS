//! System V message queues in the initial IPC namespace, using the RV64 Linux ABI.
use alloc::{
    collections::{BTreeMap, VecDeque},
    string::String,
    sync::Arc,
    vec::Vec,
};
use axerrno::{AxError, AxResult, LinuxError};
use axstd::sync::Mutex;
use axtask::WaitQueue;
use core::{
    fmt::Write,
    sync::atomic::{AtomicUsize, Ordering},
};

use crate::{cred::Cred, syscall, task::current_pcb};

const MSGMNI: usize = 32_000;
const MSGMAX: usize = 8192;
const MSGMNB: usize = 16_384;
const INDEX_RANGE: i32 = 32_768;
// Queue identifiers have a fixed number of slots. msgmax and msgmnb use the
// nonnegative range of a Linux sysctl int.
pub(crate) struct Namespace {
    max_queues: AtomicUsize,
    max_message: AtomicUsize,
    default_capacity: AtomicUsize,
    table: Mutex<Table>,
}

impl Default for Namespace {
    fn default() -> Self {
        Self { max_queues: AtomicUsize::new(MSGMNI), max_message: AtomicUsize::new(MSGMAX),
            default_capacity: AtomicUsize::new(MSGMNB), table: Mutex::new(Table {
                next_id:0, by_index:BTreeMap::new(), by_key:BTreeMap::new()
            }) }
    }
}

fn sysctl<'a>(ns: &'a crate::ipc::Namespace, path: &str) -> Option<(&'a AtomicUsize, usize)> {
    match path {
        "/proc/sys/kernel/msgmni" => Some((&ns.msg.max_queues, INDEX_RANGE as usize)),
        "/proc/sys/kernel/msgmax" => Some((&ns.msg.max_message, i32::MAX as usize)),
        "/proc/sys/kernel/msgmnb" => Some((&ns.msg.default_capacity, i32::MAX as usize)),
        _ => None,
    }
}

pub fn is_sysctl(path: &str) -> bool {
    matches!(path, "/proc/sys/kernel/msgmni" | "/proc/sys/kernel/msgmax" | "/proc/sys/kernel/msgmnb")
}

pub fn read_sysctl(ns: &crate::ipc::Namespace, path: &str) -> Option<usize> {
    sysctl(ns, path).map(|(value, _)| value.load(Ordering::Relaxed))
}

pub fn write_sysctl(ns: &crate::ipc::Namespace, path: &str, bytes: &[u8]) -> AxResult {
    let (limit, ceiling) = sysctl(ns, path).ok_or(AxError::InvalidInput)?;
    let value = core::str::from_utf8(bytes)
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .filter(|&n| n <= ceiling)
        .ok_or(AxError::InvalidInput)?;
    // Serialize publication with admission and queue initialization. Changing
    // a default does not resize an existing queue or wake its senders.
    let _table = ns.msg.table.lock();
    limit.store(value, Ordering::Relaxed);
    Ok(())
}

const IPC_CREAT: u32 = 0o1000;
const IPC_EXCL: u32 = 0o2000;
const IPC_NOWAIT: u32 = 0o4000;
const MSG_NOERROR: u32 = 0o10000;
const MSG_EXCEPT: u32 = 0o20000;
const MSG_COPY: u32 = 0o40000;
const IPC_RMID: u32 = 0;
const IPC_SET: u32 = 1;
const IPC_STAT: u32 = 2;
const IPC_INFO: u32 = 3;
const MSG_STAT: u32 = 11;
const MSG_INFO: u32 = 12;
const MSG_STAT_ANY: u32 = 13;
const DS_SIZE: usize = 120;

struct Message {
    kind: i64,
    bytes: Vec<u8>,
}

struct Queue {
    state: Mutex<State>,
    generation: AtomicUsize,
    wait: WaitQueue,
}

struct State {
    id: i32,
    key: i32,
    uid: u32,
    gid: u32,
    cuid: u32,
    cgid: u32,
    mode: u32,
    send_time: u64,
    receive_time: u64,
    change_time: u64,
    sender: i32,
    receiver: i32,
    limit: usize,
    bytes: usize,
    messages: VecDeque<Message>,
    removed: bool,
}

struct Table {
    next_id: i32,
    by_index: BTreeMap<i32, Arc<Queue>>,
    by_key: BTreeMap<i32, i32>,
}
fn now() -> u64 {
    axhal::time::wall_time().as_secs()
}
fn caller() -> (Cred, i32) {
    let pcb = current_pcb();
    let p = pcb.lock();
    (p.model.cred.clone(), p.tgid as i32)
}
fn existing(ns: &crate::ipc::Namespace, id: i32) -> AxResult<Arc<Queue>> {
    if id < 0 {
        return Err(AxError::InvalidInput);
    }
    let queue = ns.msg.table
        .lock()
        .by_index
        .get(&(id % INDEX_RANGE))
        .cloned()
        .ok_or(AxError::InvalidInput)?;
    if queue.state.lock().id != id {
        return Err(AxError::InvalidInput);
    }
    Ok(queue)
}

impl Queue {
    fn changed(&self) {
        self.generation.fetch_add(1, Ordering::Release);
        self.wait.notify_all(false);
    }
}
impl State {
    fn check_owner(&self, cred: &Cred) -> AxResult {
        if cred.is_root() || cred.euid == self.uid || cred.euid == self.cuid {
            Ok(())
        } else {
            Err(LinuxError::EPERM.into())
        }
    }
    fn check_access(&self, cred: &Cred, needed: u32) -> AxResult {
        if self.removed {
            return Err(LinuxError::EIDRM.into());
        }
        let shift = if cred.euid == self.uid || cred.euid == self.cuid {
            6
        } else if cred.in_group(self.gid) || cred.in_group(self.cgid) {
            3
        } else {
            0
        };
        if cred.is_root() || (self.mode >> shift) & needed == needed {
            Ok(())
        } else {
            Err(AxError::PermissionDenied)
        }
    }
    fn encode(&self) -> [u8; DS_SIZE] {
        let mut data = [0; DS_SIZE];
        for (i, n) in [
            (0, self.key as u32),
            (4, self.uid),
            (8, self.gid),
            (12, self.cuid),
            (16, self.cgid),
            (20, self.mode),
            (96, self.sender as u32),
            (100, self.receiver as u32),
        ] {
            data[i..i + 4].copy_from_slice(&n.to_ne_bytes());
        }
        data[24..26].copy_from_slice(&((self.id / INDEX_RANGE) as u16).to_ne_bytes());
        for (i, n) in [
            (48, self.send_time),
            (56, self.receive_time),
            (64, self.change_time),
            (72, self.bytes as u64),
            (80, self.messages.len() as u64),
            (88, self.limit as u64),
        ] {
            data[i..i + 8].copy_from_slice(&n.to_ne_bytes());
        }
        data
    }
    fn select(&self, kind: i64, flags: u32) -> Option<usize> {
        if flags & MSG_COPY != 0 {
            return usize::try_from(kind)
                .ok()
                .filter(|&i| i < self.messages.len());
        }
        if kind == 0 {
            return (!self.messages.is_empty()).then_some(0);
        }
        if kind < 0 {
            return self
                .messages
                .iter()
                .enumerate()
                .filter(|(_, m)| m.kind <= kind.saturating_abs())
                .min_by_key(|(_, m)| m.kind)
                .map(|(i, _)| i);
        }
        self.messages
            .iter()
            .position(|m| (m.kind == kind) != (flags & MSG_EXCEPT != 0))
    }
}

pub fn msgget(ns: &crate::ipc::Namespace, key: i32, flags: u32) -> AxResult<isize> {
    let (cred, _) = caller();
    let mut table = ns.msg.table.lock();
    if key != 0 {
        if let Some(&index) = table.by_key.get(&key) {
            if flags & (IPC_CREAT | IPC_EXCL) == (IPC_CREAT | IPC_EXCL) {
                return Err(AxError::AlreadyExists);
            }
            let state = table.by_index[&index].state.lock();
            state.check_access(&cred, (flags | (flags >> 3) | (flags >> 6)) & 7)?;
            return Ok(state.id as isize);
        }
        if flags & IPC_CREAT == 0 {
            return Err(AxError::NotFound);
        }
    }
    if table.by_index.len() >= ns.msg.max_queues.load(Ordering::Relaxed) {
        return Err(LinuxError::ENOSPC.into());
    }
    let (id, index) = loop {
        let id = table.next_id;
        table.next_id = id.checked_add(1).unwrap_or(0);
        let index = id % INDEX_RANGE;
        if !table.by_index.contains_key(&index) {
            break (id, index);
        }
    };
    let state = State {
        id,
        key,
        uid: cred.euid,
        gid: cred.egid,
        cuid: cred.euid,
        cgid: cred.egid,
        mode: flags & 0o777,
        send_time: 0,
        receive_time: 0,
        change_time: now(),
        sender: 0,
        receiver: 0,
        limit: ns.msg.default_capacity.load(Ordering::Relaxed),
        bytes: 0,
        messages: VecDeque::new(),
        removed: false,
    };
    let queue = Arc::new(Queue {
        state: Mutex::new(state),
        generation: AtomicUsize::new(0),
        wait: WaitQueue::new(),
    });
    table.by_index.insert(index, queue);
    if key != 0 {
        table.by_key.insert(key, index);
    }
    Ok(id as isize)
}

pub fn msgsnd(ns: &crate::ipc::Namespace, id: i32, ptr: usize, size: usize, flags: u32) -> AxResult<isize> {
    let pcb = current_pcb();
    let ty = syscall::read_user_vec(&pcb.lock(), ptr, 8)?;
    let kind = i64::from_ne_bytes(ty.try_into().unwrap());
    if id < 0 || kind <= 0 || size > ns.msg.max_message.load(Ordering::Relaxed) {
        return Err(AxError::InvalidInput);
    }
    let data = if size == 0 {
        Vec::new()
    } else {
        syscall::read_user_vec(
            &pcb.lock(),
            ptr.checked_add(8).ok_or(AxError::BadAddress)?,
            size,
        )?
    };
    let (cred, pid) = caller();
    let queue = existing(ns, id)?;
    loop {
        let observed = queue.generation.load(Ordering::Acquire);
        {
            let mut s = queue.state.lock();
            s.check_access(&cred, 2)?;
            if size <= s.limit && s.bytes <= s.limit - size && s.messages.len() < s.limit {
                s.messages.try_reserve(1).map_err(|_| AxError::NoMemory)?;
                s.messages.push_back(Message { kind, bytes: data });
                s.bytes += size;
                s.send_time = now();
                s.sender = pid;
                drop(s);
                queue.changed();
                return Ok(0);
            }
            if flags & IPC_NOWAIT != 0 {
                return Err(AxError::WouldBlock);
            }
        }
        syscall::wait_for_io(&queue.wait, &queue.generation, observed)?;
    }
}

pub fn msgrcv(ns: &crate::ipc::Namespace, id: i32, ptr: usize, size: usize, kind: i64, flags: u32) -> AxResult<isize> {
    let copy = flags & MSG_COPY != 0;
    if id < 0
        || size > isize::MAX as usize
        || (copy && (flags & IPC_NOWAIT == 0 || flags & MSG_EXCEPT != 0))
    {
        return Err(AxError::InvalidInput);
    }
    let (cred, pid) = caller();
    let queue = existing(ns, id)?;
    let copy_capacity = size.min(ns.msg.max_message.load(Ordering::Relaxed));
    let bytes = loop {
        let observed = queue.generation.load(Ordering::Acquire);
        {
            let mut s = queue.state.lock();
            s.check_access(&cred, 4)?;
            if let Some(idx) = s.select(kind, flags) {
                let message = &s.messages[idx];
                if message.bytes.len() > size && flags & MSG_NOERROR == 0 {
                    return Err(LinuxError::E2BIG.into());
                }
                if copy && message.bytes.len() > copy_capacity {
                    return Err(AxError::InvalidInput);
                }
                let count = size.min(message.bytes.len());
                let mut data = Vec::new();
                data.try_reserve_exact(8 + count)
                    .map_err(|_| AxError::NoMemory)?;
                data.extend_from_slice(&message.kind.to_ne_bytes());
                data.extend_from_slice(&message.bytes[..count]);
                if !copy {
                    let removed = s.messages.remove(idx).unwrap();
                    s.bytes -= removed.bytes.len();
                    s.receive_time = now();
                    s.receiver = pid;
                }
                break data;
            }
            if flags & IPC_NOWAIT != 0 {
                return Err(LinuxError::ENOMSG.into());
            }
        }
        syscall::wait_for_io(&queue.wait, &queue.generation, observed)?;
    };
    if !copy {
        queue.changed();
    }
    syscall::write_user_bytes(&current_pcb().lock(), ptr, &bytes)?;
    Ok((bytes.len() - 8) as isize)
}

fn info(ns: &crate::ipc::Namespace, used: bool) -> (i32, [u8; 32]) {
    let table = ns.msg.table.lock();
    let max_index = table.by_index.last_key_value().map_or(0, |(&i, _)| i);
    let (pool, map, total) = if used {
        let (mut count, mut bytes) = (0usize, 0usize);
        for q in table.by_index.values() {
            let s = q.state.lock();
            count += s.messages.len();
            bytes += s.bytes;
        }
        (table.by_index.len(), count, bytes)
    } else {
        (MSGMNI * MSGMNB / 1024, MSGMNB, MSGMNB)
    };
    let mut data = [0; 32];
    for (i, n) in [
        pool,
        map,
        ns.msg.max_message.load(Ordering::Relaxed),
        ns.msg.default_capacity.load(Ordering::Relaxed),
        ns.msg.max_queues.load(Ordering::Relaxed),
        16,
        total,
    ]
    .into_iter()
    .enumerate()
    {
        data[i * 4..i * 4 + 4].copy_from_slice(&(n.min(i32::MAX as usize) as i32).to_ne_bytes());
    }
    data[28..30].copy_from_slice(&u16::MAX.to_ne_bytes());
    (max_index, data)
}

pub fn msgctl(ns: &crate::ipc::Namespace, id: i32, cmd: u32, ptr: usize) -> AxResult<isize> {
    if id < 0 {
        return Err(AxError::InvalidInput);
    }
    let cmd = cmd & !0x100;
    let (cred, _) = caller();
    match cmd {
        IPC_INFO | MSG_INFO => {
            let (top, data) = info(ns, cmd == MSG_INFO);
            syscall::write_user_bytes(&current_pcb().lock(), ptr, &data)?;
            Ok(top as isize)
        }
        IPC_STAT | MSG_STAT | MSG_STAT_ANY => {
            let q = if cmd == IPC_STAT {
                existing(ns, id)?
            } else {
                ns.msg.table
                    .lock()
                    .by_index
                    .get(&id)
                    .cloned()
                    .ok_or(AxError::InvalidInput)?
            };
            let (result, data) = {
                let s = q.state.lock();
                if s.removed {
                    return Err(LinuxError::EIDRM.into());
                }
                if cmd != MSG_STAT_ANY {
                    s.check_access(&cred, 4)?;
                }
                (if cmd == IPC_STAT { 0 } else { s.id }, s.encode())
            };
            syscall::write_user_bytes(&current_pcb().lock(), ptr, &data)?;
            Ok(result as isize)
        }
        IPC_SET => {
            let input = syscall::read_user_vec(&current_pcb().lock(), ptr, DS_SIZE)?;
            let q = existing(ns, id)?;
            let mut s = q.state.lock();
            if s.removed {
                return Err(LinuxError::EIDRM.into());
            }
            s.check_owner(&cred)?;
            let limit = u64::from_ne_bytes(input[88..96].try_into().unwrap()) as usize;
            if limit > ns.msg.default_capacity.load(Ordering::Relaxed) && !cred.is_root() {
                return Err(LinuxError::EPERM.into());
            }
            let uid = u32::from_ne_bytes(input[4..8].try_into().unwrap());
            let gid = u32::from_ne_bytes(input[8..12].try_into().unwrap());
            if uid == u32::MAX || gid == u32::MAX {
                return Err(AxError::InvalidInput);
            }
            s.uid = uid;
            s.gid = gid;
            s.mode = u32::from_ne_bytes(input[20..24].try_into().unwrap()) & 0o777;
            s.limit = limit;
            s.change_time = now();
            drop(s);
            q.changed();
            Ok(0)
        }
        IPC_RMID => {
            let mut table = ns.msg.table.lock();
            let index = id % INDEX_RANGE;
            let q = table
                .by_index
                .get(&index)
                .cloned()
                .ok_or(AxError::InvalidInput)?;
            let mut s = q.state.lock();
            if s.id != id {
                return Err(AxError::InvalidInput);
            }
            s.check_owner(&cred)?;
            s.removed = true;
            s.messages.clear();
            s.bytes = 0;
            if s.key != 0 {
                table.by_key.remove(&s.key);
            }
            table.by_index.remove(&index);
            drop(s);
            drop(table);
            q.changed();
            Ok(0)
        }
        _ => Err(AxError::InvalidInput),
    }
}

pub fn proc_queues(ns: &crate::ipc::Namespace) -> Vec<u8> {
    let mut text = String::from(
        "       key      msqid perms      cbytes       qnum lspid lrpid   uid   gid  cuid  cgid      stime      rtime      ctime\n",
    );
    let table = ns.msg.table.lock();
    for q in table.by_index.values() {
        let s = q.state.lock();
        let _ = writeln!(
            text,
            "{:10} {:10} {:5o} {:11} {:10} {:5} {:5} {:5} {:5} {:5} {:5} {:10} {:10} {:10}",
            s.key,
            s.id,
            s.mode,
            s.bytes,
            s.messages.len(),
            s.sender,
            s.receiver,
            s.uid,
            s.gid,
            s.cuid,
            s.cgid,
            s.send_time,
            s.receive_time,
            s.change_time
        );
    }
    text.into_bytes()
}
