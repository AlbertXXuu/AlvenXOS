

//! Process management module for multi-process support.
//!
//! This module implements the Process Control Block (PCB), process manager,
//! and related data structures needed to extend ArceOS from a unikernel
//! to a multi-process system supporting fork/execve/wait/exit.

extern crate alloc;

use alloc::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    string::String,
    sync::Arc,
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use axmm::AddrSpace;
use axstd::sync::Mutex;
use memory_addr::{PAGE_SIZE_4K, VirtAddr};
use axerrno::{AxError, AxResult};

use crate::cred::{ProcModel, Session};

/// Process ID type.
pub type Pid = usize;

/// PID of the init process.
///
/// Init is created before any test runs (`main()` calls
/// [`ensure_init_process`] first), which is what makes `PID 1` really mean
/// "init" instead of "the first test process". It is the **reaper of
/// orphans**: when a process dies, its surviving children are re-parented onto
/// init (see [`on_process_exit`]), so every orphaned zombie has a live parent
/// that can collect it.
pub const INIT_PID: Pid = 1;

/// Process state enumeration.
///
/// 维度二：这是 Linux 六态状态机的内核侧投影。
///
/// ```text
///                   fork
///                     │
///                     ▼
///    ┌──────────►  Ready  ◄──────────┐
///    │              │                │
///    │ schedule     │                │ SIGCONT / PTRACE_CONT
///    │              ▼                │
///  Blocked ◄──── Running ──► Stopped ─┐
///    │              │  │              │
///    │              │  └── ptrace ─► Traced
///    │              │                 │
///    │              └───── exit ──────┴──► Exited (zombie)
/// ```
///
/// `Stopped` 与 `Traced` 的区别只在"谁让它停的"：前者是作业控制信号，
/// 后者是 `ptrace`。两者对 `wait4()` 的报告方式相同（`WIFSTOPPED`），
/// 所以 `task.rs` 里用同一套停机/恢复原语实现。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessState {
    Ready,
    Running,
    Blocked,
    /// 作业控制停机（`SIGSTOP`/`SIGTSTP`/`SIGTTIN`/`SIGTTOU`）。
    Stopped,
    /// 被 `ptrace` 停住（断点、单步、syscall 停、`PTRACE_ATTACH`）。
    Traced,
    Exited,
}

/// Maximum number of file descriptors per process.
pub const MAX_FD: usize = 1024;

/// Normal pipes start at 16 pages. Under per-user memory pressure new
/// unprivileged pipes retain two pages so readers and writers can progress.
const DEFAULT_PIPE_PAGES: usize = 16;
pub const PIPE_MAX_SIZE: usize = 1024 * 1024;
static PIPE_PAGES: Mutex<BTreeMap<u32, usize>> = Mutex::new(BTreeMap::new());

pub fn pipe_soft_pages() -> usize {
    // Keep at most 1/64 of the configured guest heap in ordinary reservations
    // for one unprivileged user before reducing the size of subsequent pipes.
    let allocator = axalloc::global_allocator();
    ((allocator.used_pages() + allocator.available_pages()) / 64)
        .max(DEFAULT_PIPE_PAGES)
}

#[derive(Clone, Copy)]
pub enum PipeWrite {
    Stream,
    Packet,
    File { offset: usize },
}

struct PipePage {
    pinned: Option<axmm::PinnedUserPage>,
    end: usize,
    unread: usize,
    source: PipeWrite,
}

/// Ordinary writes store bytes. User-spliced slots hold readable frames instead.
/// Page descriptors also track packet boundaries and mergeable ordinary writes.
#[derive(Default)]
pub struct PipeBuffer {
    pinned_bytes: usize,
    bytes: VecDeque<u8>,
    // Local stream socket pairs use byte capacity and have no pipe pages.
    pages: Option<VecDeque<PipePage>>,
}

impl PipeBuffer {
    pub fn len(&self) -> usize { self.bytes.len() + self.pinned_bytes }
    pub fn is_empty(&self) -> bool { self.len() == 0 }

    pub fn occupied_capacity(&self) -> usize {
        self.pages.as_ref().map_or(self.len(), |pages| pages.len() * PAGE_SIZE_4K)
    }

    pub fn write(&mut self, capacity: usize, input: &[u8], source: PipeWrite) -> AxResult<usize> {
        let Some(pages) = &mut self.pages else {
            let n = input.len().min(capacity - self.bytes.len());
            self.bytes.try_reserve(n).map_err(|_| AxError::NoMemory)?;
            self.bytes.extend(&input[..n]);
            return Ok(n);
        };

        // Linux merges only the leading remainder of a write, and only when
        // it fits wholly after the last ordinary buffer. Bytes removed from
        // the head of that page never make additional space at its end.
        let tail = input.len() % PAGE_SIZE_4K;
        let merged = if !matches!(source, PipeWrite::File { .. }) && pages.back().is_some_and(|p|
            matches!(p.source, PipeWrite::Stream) && tail <= PAGE_SIZE_4K - p.end)
        { tail } else { 0 };
        let mut offset = match source {
            PipeWrite::File { offset } => offset % PAGE_SIZE_4K,
            _ => 0,
        };
        let free = capacity - pages.len() * PAGE_SIZE_4K;
        let fresh = (input.len() - merged).min(free.saturating_sub(offset));
        let count = merged + fresh;
        if count == 0 { return Ok(0); }
        self.bytes.try_reserve(count).map_err(|_| AxError::NoMemory)?;
        if fresh != 0 {
            pages.try_reserve((offset + fresh).div_ceil(PAGE_SIZE_4K)).map_err(|_| AxError::NoMemory)?;
        }
        if merged != 0 {
            let page = pages.back_mut().unwrap();
            page.end += merged;
            page.unread += merged;
        }
        let mut remaining = fresh;
        while remaining != 0 {
            let n = remaining.min(PAGE_SIZE_4K - offset);
            pages.push_back(PipePage { end: offset + n, unread: n, source, pinned: None });
            remaining -= n;
            offset = 0;
        }
        self.bytes.extend(&input[..count]);
        Ok(count)
    }

    pub fn push_user_page(&mut self, page: axmm::PinnedUserPage, offset: usize, count: usize) -> AxResult<usize> {
        let pages = self.pages.as_mut().ok_or(AxError::BadFileDescriptor)?;
        pages.try_reserve(1).map_err(|_| AxError::NoMemory)?;
        pages.push_back(PipePage {
            end: offset + count, unread: count, source: PipeWrite::File { offset }, pinned: Some(page),
        });
        self.pinned_bytes += count;
        Ok(count)
    }

    pub fn first_slot_len(&self) -> usize {
        self.pages.as_ref().and_then(|p| p.front()).map_or(self.len(), |p| p.unread)
    }

    /// Inspect bytes without consuming a packet or releasing a pipe slot.
    pub fn peek_for_splice(&self, count: usize) -> AxResult<Vec<u8>> {
        let count = count.min(self.len());
        let mut data = Vec::new();
        data.try_reserve_exact(count).map_err(|_| AxError::NoMemory)?;
        if self.pinned_bytes == 0 {
            data.extend(self.bytes.iter().take(count).copied());
            return Ok(data);
        }
        let mut bytes = self.bytes.iter().copied();
        for slot in self.pages.as_ref().expect("pinned bytes belong to a pipe") {
            if data.len() == count { break; }
            let n = slot.unread.min(count - data.len());
            if let Some(page) = &slot.pinned {
                let start = data.len();
                data.resize(start + n, 0);
                page.copy_into(slot.end - slot.unread, &mut data[start..]);
            } else {
                data.extend(bytes.by_ref().take(n));
            }
        }
        Ok(data)
    }

    /// Consume only the bytes that the destination accepted.
    pub fn consume_for_splice(&mut self, count: usize, capacity: usize) -> bool {
        let was_full = self.occupied_capacity() == capacity;
        self.discard_front(count);
        was_full && self.occupied_capacity() < capacity
    }

    fn discard_front(&mut self, count: usize) {
        let mut ordinary = count;
        if let Some(pages) = &mut self.pages {
            let mut remaining = count;
            while remaining != 0 {
                let page = pages.front_mut().expect("queued pipe bytes have a page");
                let advance = remaining.min(page.unread);
                if page.pinned.is_some() {
                    ordinary -= advance;
                    self.pinned_bytes -= advance;
                }
                page.unread -= advance;
                remaining -= advance;
                if page.unread == 0 { pages.pop_front(); }
            }
        }
        self.bytes.drain(..ordinary);
    }

    pub fn move_splice_to(&mut self, output: &mut Self, capacity: usize, count: usize) -> AxResult<usize> {
        let limit = count.min(self.len());
        let mut copied = 0;
        while copied < limit {
            let space = capacity.saturating_sub(output.occupied_capacity());
            if space == 0 {
                break;
            }
            let count = (limit - copied).min(space).min(self.first_slot_len());
            // A stream socket has no page descriptors. Split its bytes into slots
            // when splicing to a pipe, and materialize a source pin when splicing to a socket.
            let count = if self.pages.is_none() && output.pages.is_some() {
                count.min(PAGE_SIZE_4K)
            } else { count };
            let front = self.pages.as_ref().and_then(|p| p.front());
            let pin = front.and_then(|p| p.pinned.as_ref());
            let start = front.map_or(0, |p| p.end - p.unread);
            let keep_pin = pin.is_some() && output.pages.is_some();
            if (!keep_pin && output.bytes.try_reserve(count).is_err())
                || output.pages.as_mut().is_some_and(|p| p.try_reserve(1).is_err())
            {
                if copied == 0 { return Err(AxError::NoMemory); }
                break;
            }
            if let Some(pages) = &mut output.pages {
                let source = front.filter(|p| count == p.unread || matches!(p.source, PipeWrite::Packet))
                    .map_or(PipeWrite::File { offset: start }, |p| p.source);
                pages.push_back(PipePage {
                    end: start + count, unread: count, source, pinned: pin.cloned(),
                });
            }
            match pin {
                Some(_) if keep_pin => output.pinned_bytes += count,
                Some(page) => {
                    // VecDeque can wrap. The destination reservation above covers all bytes.
                    let old = output.bytes.len();
                    output.bytes.resize(old + count, 0);
                    page.copy_into(start, &mut output.bytes.make_contiguous()[old..]);
                }
                None => output.bytes.extend(self.bytes.iter().take(count).copied()),
            }
            self.discard_front(count);
            copied += count;
        }
        Ok(copied)
    }

    /// Copy complete pipe slots without consuming the source. Copied slots
    /// preserve packet boundaries and cannot be merged with later writes.
    pub fn duplicate_for_tee(
        &self,
        output: &mut Self,
        capacity: usize,
        count: usize,
    ) -> AxResult<usize> {
        let input_pages = self.pages.as_ref().ok_or(AxError::InvalidInput)?;
        let output_pages = output.pages.as_mut().ok_or(AxError::InvalidInput)?;
        let mut source = self.bytes.iter().copied();
        let mut duplicated = 0;
        for page in input_pages {
            if duplicated == count || output_pages.len() * PAGE_SIZE_4K >= capacity {
                break;
            }
            let size = page.unread.min(count - duplicated);
            if (page.pinned.is_none() && output.bytes.try_reserve(size).is_err()) || output_pages.try_reserve(1).is_err() {
                if duplicated == 0 {
                    return Err(AxError::NoMemory);
                }
                break;
            }
            let start = page.end - page.unread;
            let kind = if matches!(page.source, PipeWrite::Packet) {
                PipeWrite::Packet
            } else {
                PipeWrite::File { offset: start }
            };
            if page.pinned.is_some() {
                output.pinned_bytes += size;
            } else {
                output.bytes.extend(source.by_ref().take(size));
            }
            output_pages.push_back(PipePage { end: start + size, unread: size, source: kind, pinned: page.pinned.clone() });
            duplicated += size;
        }
        Ok(duplicated)
    }

    /// Return whether removing the data makes more write space available to
    /// a blocked writer or an edge-triggered observer.
    pub fn read(&mut self, count: usize, capacity: usize) -> AxResult<(Vec<u8>, bool)> {
        let limit = count.min(self.len());
        let mut take = limit;
        let mut consume = limit;
        if let Some(pages) = &self.pages {
            let mut before = 0;
            for page in pages {
                if before >= limit { break; }
                if matches!(page.source, PipeWrite::Packet) {
                    consume = before + page.unread;
                    take = limit.min(consume);
                    break;
                }
                before += page.unread;
            }
        }
        let data = self.peek_for_splice(take)?;
        let newly_writable = self.consume_for_splice(consume, capacity);
        Ok((data, newly_writable || self.pages.is_none() && consume != 0))
    }
}

pub struct MemPipe {
    pub ino: u64,
    pub buffer: Mutex<PipeBuffer>,
    pub datagrams: Option<crate::unix_dgram::Datagrams>,
    pub readers: AtomicUsize,
    pub writers: AtomicUsize,
    pub reader_opens: AtomicUsize,
    pub writer_opens: AtomicUsize,
    pub read_wait: Arc<axtask::WaitQueue>,
    pub read_generation: AtomicUsize,
    pub write_wait: axtask::WaitQueue,
    pub write_generation: AtomicUsize,
    capacity: AtomicUsize,
    // Socket pairs use this buffer type but do not consume pipe quotas.
    owner: Option<u32>,
}

impl MemPipe {
    pub fn new() -> Self {
        static NEXT_PIPE_INO: AtomicU64 = AtomicU64::new(1);
        Self {
            ino: NEXT_PIPE_INO.fetch_add(1, Ordering::Relaxed),
            buffer: Mutex::new(PipeBuffer::default()),
            datagrams: None,
            readers: AtomicUsize::new(1),
            writers: AtomicUsize::new(1),
            reader_opens: AtomicUsize::new(0),
            writer_opens: AtomicUsize::new(0),
            read_wait: Arc::new(axtask::WaitQueue::new()),
            read_generation: AtomicUsize::new(0),
            write_wait: axtask::WaitQueue::new(),
            write_generation: AtomicUsize::new(0),
            capacity: AtomicUsize::new(DEFAULT_PIPE_PAGES * PAGE_SIZE_4K),
            owner: None,
        }
    }

    pub fn new_datagram_pair_queue() -> Self {
        let mut pipe = Self::new();
        pipe.datagrams = Some(Default::default());
        pipe
    }

    fn new_pipe(uid: u32, privileged: bool) -> Self {
        let mut pipe = Self::new();
        let mut charges = PIPE_PAGES.lock();
        let charged = charges.entry(uid).or_default();
        let pages = if !privileged && *charged + DEFAULT_PIPE_PAGES > pipe_soft_pages() {
            2
        } else {
            DEFAULT_PIPE_PAGES
        };
        *charged += pages;
        pipe.owner = Some(uid);
        pipe.buffer.get_mut().pages = Some(VecDeque::new());
        pipe.capacity.store(pages * PAGE_SIZE_4K, Ordering::Relaxed);
        pipe
    }

    pub fn new_fifo(uid: u32, privileged: bool) -> Self {
        let mut stream = Self::new_pipe(uid, privileged);
        *stream.readers.get_mut() = 0;
        *stream.writers.get_mut() = 0;
        stream
    }

    pub fn capacity(&self) -> usize {
        self.capacity.load(Ordering::Acquire)
    }

    pub fn resize(&self, requested: u32, privileged: bool) -> AxResult<usize> {
        let capacity = (requested as usize).max(PAGE_SIZE_4K)
            .checked_next_power_of_two()
            .filter(|size| *size <= i32::MAX as usize)
            .ok_or(AxError::InvalidInput)?;
        let owner = self.owner.ok_or(AxError::InvalidInput)?;
        let bytes = self.buffer.lock();
        if capacity < bytes.occupied_capacity() {
            return Err(AxError::ResourceBusy);
        }
        let old = self.capacity();
        let mut charges = PIPE_PAGES.lock();
        let charged = charges.get_mut(&owner).ok_or(AxError::BadState)?;
        let new_charge = *charged - old / PAGE_SIZE_4K + capacity / PAGE_SIZE_4K;
        if capacity > old && !privileged && (capacity > PIPE_MAX_SIZE || new_charge > pipe_soft_pages()) {
            return Err(axerrno::LinuxError::EPERM.into());
        }
        *charged = new_charge;
        self.capacity.store(capacity, Ordering::Release);
        drop(charges);
        drop(bytes);
        if capacity > old {
            self.notify_writers();
        }
        Ok(capacity)
    }

    pub fn notify_readers(&self) {
        self.read_generation.fetch_add(1, Ordering::Release);
        self.read_wait.notify_all(false);
    }

    pub fn notify_writers(&self) {
        self.write_generation.fetch_add(1, Ordering::Release);
        self.write_wait.notify_all(false);
    }
}

impl Drop for MemPipe {
    fn drop(&mut self) {
        if let Some(owner) = self.owner {
            let mut charges = PIPE_PAGES.lock();
            if let Some(pages) = charges.get_mut(&owner) {
                *pages -= *self.capacity.get_mut() / PAGE_SIZE_4K;
                if *pages == 0 {
                    charges.remove(&owner);
                }
            }
        }
    }
}

impl core::fmt::Debug for MemPipe {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("MemPipe")
    }
}

/// A CLONE_VFORK caller can reuse the child's stack only after exec or exit.
pub struct VforkCompletion {
    released: AtomicBool,
    waiters: axtask::WaitQueue,
}

impl VforkCompletion {
    pub fn new() -> Self {
        Self { released: AtomicBool::new(false), waiters: axtask::WaitQueue::new() }
    }

    pub fn wait(&self) {
        self.waiters.wait_until(|| self.released.load(Ordering::Acquire));
    }

    pub fn release(&self) {
        self.released.store(true, Ordering::Release);
        self.waiters.notify_all(false);
    }
}

/// What an fd refers to.
#[derive(Debug, Clone)]
pub enum FdKind {
    File,
    Dir,
    Stdin,
    Stdout,
    StdErr,
    /// 阶段 8：字符设备（`/dev/{null,zero,full,random,urandom,tty,console}`）。
    ///
    /// 存的是**节点**而不是驱动：`read`/`write`/`poll` 都走
    /// `node.driver`，节点是 `&'static`，复制 fd 不增加任何引用计数。
    /// 以前 `/dev/null`、`/dev/zero` 是枚举里的两个特例，现在它们只是
    /// [`crate::drivers::chardev`] 节点表里的两项，语义完全没变。
    Char(&'static crate::drivers::chardev::CharNode),
    /// 阶段 8：块设备（`/dev/vda`，根文件系统所在盘）。
    Block(&'static crate::drivers::blockdev::BlockNode),
    PipeRead(Arc<MemPipe>),
    PipeWrite(Arc<MemPipe>),
    PipeReadWrite(Arc<MemPipe>),
    SpecialPath,
    /// Bidirectional AF_UNIX socketpair endpoint.
    SocketPair { rx: Arc<MemPipe>, tx: Arc<MemPipe> },
    /// 维度四：`eventfd(2)` —— 一个能被 `poll`/`epoll` 等的 64 位计数器。
    EventFd(Arc<EventFdObj>),
    /// 维度四：`timerfd(2)` —— 到点后可读的定时器。
    TimerFd(Arc<TimerFdObj>),
    /// 维度四：`signalfd(2)` —— 把信号变成可读的 fd。
    SignalFd(Arc<SignalFdObj>),
    /// Epoll interest list shared by duplicated and inherited descriptors.
    Epoll(Arc<crate::epoll::Epoll>),
}

/// An event counter and its waiters belong to the open file description.
pub struct EventFdObj {
    count: Mutex<u64>,
    semaphore: bool,
    pub wait: axtask::WaitQueue,
    pub read_generation: AtomicUsize,
    pub write_generation: AtomicUsize,
}

impl EventFdObj {
    pub const MAX: u64 = u64::MAX - 1;

    pub fn new(init: u32, semaphore: bool) -> Self {
        Self {
            count: Mutex::new(init.into()),
            semaphore,
            wait: axtask::WaitQueue::new(),
            read_generation: AtomicUsize::new(0),
            write_generation: AtomicUsize::new(0),
        }
    }

    pub fn try_read(&self) -> Option<u64> {
        let mut count = self.count.lock();
        if *count == 0 { return None; }
        let value = if self.semaphore { 1 } else { *count };
        *count -= value;
        self.write_generation.fetch_add(1, Ordering::Release);
        drop(count);
        self.wait.notify_all(false);
        Some(value)
    }

    pub fn try_write(&self, value: u64) -> bool {
        let mut count = self.count.lock();
        if value > Self::MAX - *count { return false; }
        *count += value;
        self.read_generation.fetch_add(1, Ordering::Release);
        drop(count);
        self.wait.notify_all(false);
        true
    }

    /// Return the level and both wake sequences under the same counter lock.
    pub fn sample(&self) -> (u64, [u64; 3]) {
        let count = self.count.lock();
        (*count, [self.read_generation.load(Ordering::Relaxed) as u64,
                  self.write_generation.load(Ordering::Relaxed) as u64, 0])
    }
}

impl core::fmt::Debug for EventFdObj {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("EventFd")
    }
}

/// A timer and its unread expiration count are shared by duplicate descriptors.
#[derive(Debug)]
pub struct TimerFdObj {
    pub clockid: usize,
    pub state: Mutex<TimerFdState>,
}

#[derive(Debug, Default)]
pub struct TimerFdState {
    pub interval: u64,
    pub deadline: u64,
    pub expirations: u64,
    pub absolute_realtime: bool,
}

impl TimerFdState {
    pub fn now(&self) -> u64 {
        let now = if self.absolute_realtime { axhal::time::wall_time() }
            else { axhal::time::monotonic_time() };
        now.as_nanos().min(u64::MAX as u128) as u64
    }

    /// Fold all elapsed periods into the pending count without losing the
    /// original phase. Polling and gettime observe this count without consuming it.
    pub fn refresh(&mut self) -> u64 {
        let now = self.now();
        if self.deadline != 0 && now >= self.deadline {
            let elapsed = now - self.deadline;
            let ticks = if self.interval == 0 { 1 } else { 1 + elapsed / self.interval };
            self.expirations = self.expirations.saturating_add(ticks);
            self.deadline = if self.interval == 0 { 0 }
                else { now.saturating_add(self.interval - elapsed % self.interval) };
        }
        self.deadline.saturating_sub(now)
    }
}

/// `signalfd(2)` 的内核对象：只保存关心的信号掩码，真正的 pending 数据还是
/// 从 PCB 的 `pending_signals` / `model.rt_pending` 里取。
#[derive(Debug)]
pub struct SignalFdObj {
    pub mask: AtomicU64,
}

/// File descriptor table for a process.
pub struct FdTable {
    pub(super) lock_owner: Option<usize>,
    table: Vec<Option<FdEntry>>,
    /// Socket file descriptors (fd -> socket + descriptor flags).
    ///
    /// 阶段 7：a socket is not a filesystem object, so it cannot be an
    /// [`FdEntry`] (there is no path and no file offset). It still needs
    /// descriptor flags of its own, because `CLOEXEC` must work for sockets the
    /// same way it does for files -- hence the small [`SocketFd`] wrapper
    /// instead of a bare `Arc<Socket>`. The flags are kept *next to* the socket
    /// on purpose: a separate `fd -> flags` map could be left behind when the
    /// descriptor is closed or reused.
    sockets: BTreeMap<usize, SocketFd>,
}

/// An FD keeps its own close-on-exec bit. Duplicates and inherited FDs share
/// the underlying socket, including its nonblocking mode.
pub struct SocketFd {
    ino: u64,
    pub socket: Arc<crate::net::Socket>,
    append: Arc<AtomicU32>,
    /// Flags stored in the descriptor rather than in the shared socket.
    pub flags: u32,
}

/// Duplicated descriptors and in-flight I/O share an open file description.
/// A pipe only loses its reader/writer when the last such reference goes away.
#[derive(Debug)]
pub(super) struct OpenFileStatus {
    flags: AtomicU32,
    pipe_endpoint: Option<FdKind>,
    #[cfg(target_arch = "riscv64")]
    pub(crate) cpu_latency: Option<crate::drivers::cpu_latency::Request>,
}

impl Drop for OpenFileStatus {
    fn drop(&mut self) {
        if let Some(kind) = &self.pipe_endpoint { kind.release_endpoint(); }
    }
}

/// A single file descriptor entry.
#[derive(Debug, Clone)]
pub struct FdEntry {
    pub fd: usize,
    pub flags: u32,
    pub path: String,
    pub offset: Arc<Mutex<u64>>,
    /// Directory cookies index a stable name list shared by dup and fork.
    pub directory_entries: Option<Arc<Mutex<Vec<crate::memfs::DirectoryRecord>>>>,
    pub kind: FdKind,
    pub file_system: crate::memfs::FileSystem,
    pub special: Option<Arc<crate::memfs::SpecialNode>>,
    pub mount_writer: Option<Arc<crate::memfs::MountWriter>>,
    pub file_access: Option<Arc<crate::memfs::FileAccess>>,
    pub(super) open_status: Arc<OpenFileStatus>,
    /// Regular overlay files remain open independently of their names.
    pub file: Option<crate::memfs::FileHandle>,
    pub fat_file: Option<Arc<crate::vfat::FatFile>>,
    pub proc_ipc: Option<Arc<crate::ipc::Namespace>>,
    pub proc_snapshot: Option<Arc<Vec<u8>>>,
    pub proc_pagemap: Option<alloc::sync::Weak<Mutex<AddrSpace>>>,
    /// Immutable contents of a symlink opened with O_PATH | O_NOFOLLOW.
    pub link_target: Option<Arc<str>>,
    pub directory_flags: Option<Arc<Mutex<crate::memfs::DirectoryFlags>>>,
}

impl FdEntry {
    pub fn new(fd: usize, flags: u32, path: String, kind: FdKind) -> Self {
        let pipe_endpoint = match &kind {
            FdKind::PipeRead(_) | FdKind::PipeWrite(_) | FdKind::PipeReadWrite(_)
                | FdKind::SocketPair { .. } => Some(kind.clone()),
            _ => None,
        };
        #[cfg(target_arch = "riscv64")]
        let cpu_latency = (flags & O_PATH == 0
            && matches!(&kind, FdKind::Char(node) if crate::drivers::cpu_latency::is_node(node)))
            .then(crate::drivers::cpu_latency::Request::new);
        Self {
            fd,
            flags,
            path,
            offset: Arc::new(Mutex::new(0)),
            directory_entries: matches!(kind, FdKind::Dir).then(|| Arc::new(Mutex::new(Vec::new()))),
            kind,
            file_system: crate::memfs::FileSystem::default(),
            file: None,
            fat_file: None,
            proc_ipc: None,
            proc_snapshot: None,
            proc_pagemap: None,
            link_target: None,
            directory_flags: None,
            special: None,
            mount_writer: None,
            file_access: None,
            open_status: Arc::new(OpenFileStatus {
                flags: AtomicU32::new(flags & SHARED_STATUS_FLAGS),
                pipe_endpoint,
                #[cfg(target_arch = "riscv64")]
                cpu_latency,
            }),
        }
    }

    pub fn effective_flags(&self) -> u32 {
        (self.flags & !SHARED_STATUS_FLAGS) | self.open_status.flags.load(Ordering::Acquire)
    }

    pub fn check_attr_change(&self) -> AxResult {
        if let Some(file) = &self.file { return file.check_attr_change(); }
        if let Some(flags) = &self.directory_flags { return flags.lock().flags.check_write(false); }
        Ok(())
    }

    /// The open descriptor pins this inode even through unlink or rename.
    pub fn record_inode(&self) -> Option<usize> {
        self.file.as_ref().map(|f| f.identity())
            .or_else(|| self.fat_file.as_ref().map(|f| Arc::as_ptr(f) as usize))
            .or_else(|| self.directory_flags.as_ref().map(|d| Arc::as_ptr(d) as usize))
    }

    pub fn file_metadata(&self) -> Option<crate::memfs::Meta> {
        if let Some(file) = &self.fat_file { return file.metadata(); }
        if let Some(dir) = &self.directory_flags { return Some(dir.lock().meta.clone()); }
        match &self.file {
            Some(file) => Some(file.metadata()),
            None => self.file_system.metadata(&self.path),
        }
    }

    pub fn read_file(&self) -> Option<Vec<u8>> {
        if let Some(file) = &self.fat_file { return file.read_all(); }
        match &self.file {
            Some(file) => file.read_all(),
            None => self.file_system.read_all(&self.path),
        }
    }

    pub fn read_file_at(&self, offset: u64, count: usize) -> AxResult<Vec<u8>> {
        if let Some(file) = &self.fat_file { return file.read_at(offset,count); }
        if let Some(mapping) = &self.proc_pagemap {
            let Some(aspace) = mapping.upgrade() else { return Ok(Vec::new()); };
            return Ok(aspace.lock().read_pagemap(offset, count)?);
        }
        if let Some(snapshot) = &self.proc_snapshot {
            return Ok(crate::memfs::read_range(snapshot, offset, count).to_vec());
        }
        match &self.file {
            Some(file) => file.read_at(offset, count),
            None => self.file_system.read_at(&self.path, offset, count),
        }
    }

    #[cfg(target_arch = "riscv64")]
    pub fn read_memory_file_at(&self, offset: u64, output: &mut [u8]) -> Option<usize> {
        if self.fat_file.is_some() || self.proc_pagemap.is_some() || self.proc_snapshot.is_some() {
            return None;
        }
        self.file.as_ref()?.read_memory_at(offset, output)
    }

    pub fn write_file_at(&self, offset: Option<u64>, data: &[u8]) -> AxResult<(usize, u64)> {
        // Block-device backing writes run on behalf of the filesystem.
        self.write_file_limited(offset, data, &crate::memfs::FileSizeLimit::new(u64::MAX))
    }

    pub fn write_file_limited(&self, offset: Option<u64>, data: &[u8], limit: &crate::memfs::FileSizeLimit) -> AxResult<(usize, u64)> {
        if crate::procfs::is_writable_sysctl(&self.path) {
            if offset.unwrap_or(0) != 0 { return Err(AxError::InvalidInput); }
            if !data.is_empty() { crate::procfs::write_sysctl(self.proc_ipc.as_ref().ok_or(AxError::BadFileDescriptor)?, &self.path, data)?; }
            return Ok((data.len(), data.len() as u64));
        }
        if let Some(file) = &self.fat_file { return file.write_at(offset,data,limit); }
        match &self.file {
            Some(file) => file.write_at(offset, data, limit),
            None => self.file_system.write_limited(&self.path, offset, data, limit),
        }
    }


    /// Assign a new descriptor number to the same open file description.
    pub fn dup_handle(&self, fd: usize) -> Self {
        Self { fd, ..self.clone() }
    }
}

impl FdKind {
    pub fn release_endpoint(&self) {
        match self {
            FdKind::PipeRead(p) => {
                if p.readers.fetch_sub(1, Ordering::AcqRel) == 1 {
                    p.notify_writers();
                }
            }
            FdKind::PipeWrite(p) => {
                if p.writers.fetch_sub(1, Ordering::AcqRel) == 1 {
                    p.notify_readers();
                }
            }
            FdKind::PipeReadWrite(p) => {
                if p.readers.fetch_sub(1, Ordering::AcqRel) == 1 { p.notify_writers(); }
                if p.writers.fetch_sub(1, Ordering::AcqRel) == 1 { p.notify_readers(); }
            }
            FdKind::SocketPair { rx, tx } => {
                if rx.readers.fetch_sub(1, Ordering::AcqRel) == 1 {
                    rx.notify_writers();
                }
                if tx.writers.fetch_sub(1, Ordering::AcqRel) == 1 {
                    tx.notify_readers();
                }
            }
            _ => {}
        }
    }
}

/// File open flags.
pub const O_RDONLY: u32 = 0;
pub const O_WRONLY: u32 = 1;
pub const O_RDWR: u32 = 2;
pub const O_CREAT: u32 = 0o100;
pub const O_TRUNC: u32 = 0o1000;
pub const O_CLOEXEC: u32 = 0o2000000;
pub const O_DIRECTORY: u32 = 0o200000;
pub const O_EXCL: u32 = 0o200;
pub const O_APPEND: u32 = 0o2000;
pub const O_DIRECT: u32 = 0o40000;
const SHARED_STATUS_FLAGS: u32 = O_NONBLOCK | O_APPEND | O_DIRECT;
pub const O_NONBLOCK: u32 = 0o4000;
pub const O_PATH: u32 = 0o10000000;
pub const AT_FDCWD: isize = -100;

/// Maximum signal number supported (matching axtask).
pub const MAX_SIGNUM: usize = axtask::MAX_SIGNUM;

/// Signal handler type: the function pointer (0 = SIG_DFL, 1 = SIG_IGN).
pub type SignalHandler = usize;

/// Signal action structure compatible with axtask::SigAction.
#[derive(Debug, Clone, Copy)]
pub struct SigAction {
    /// Signal handler function pointer (user-space address).
    /// 0 = SIG_DFL (default), 1 = SIG_IGN (ignore).
    pub handler: SignalHandler,
    /// Signal mask during handler execution.
    pub mask: axtask::SigSet,
    /// Flags (SA_SIGINFO, SA_RESTART, etc. - simplified).
    pub flags: u32,
    /// Restorer function pointer (for sigreturn).
    pub restorer: SignalHandler,
}

impl Default for SigAction {
    fn default() -> Self {
        Self {
            handler: 0, // SIG_DFL
            mask: axtask::SigSet::new(),
            flags: 0,
            restorer: 0,
        }
    }
}

impl From<&SigAction> for axtask::SigAction {
    fn from(a: &SigAction) -> Self {
        axtask::SigAction {
            sa_handler: a.handler,
            sa_mask: a.mask,
            sa_flags: a.flags,
            sa_restorer: a.restorer,
        }
    }
}

impl From<&axtask::SigAction> for SigAction {
    fn from(a: &axtask::SigAction) -> Self {
        SigAction {
            handler: a.sa_handler,
            mask: a.sa_mask,
            flags: a.sa_flags,
            restorer: a.sa_restorer,
        }
    }
}

/// Signal stack information.
#[derive(Debug, Clone, Copy)]
pub struct SigStackInfo {
    /// Base address of the signal stack.
    pub base: usize,
    /// Size of the signal stack.
    pub size: usize,
    /// Flags (SS_ONSTACK, SS_DISABLE).
    pub flags: u32,
}

impl SigStackInfo {
    pub const AUTODISARM: u32 = 1 << 31;
}

impl Default for SigStackInfo {
    fn default() -> Self {
        Self {
            base: 0,
            size: 0,
            flags: 2, // SS_DISABLE
        }
    }
}

/// Thread-group bookkeeping, shared by every thread of one process.
///
/// 阶段 5：一个"进程"就是一个线程组。每个线程仍然有自己的 PCB（`pid` == 它
/// 的 TID，调度器一个任务一个 PCB），但 PCB 里记着组 ID `tgid`（== leader 的
/// PID）和一个指向本结构的 `Arc`。这样 `exit_group()`、`kill()` 和 `wait4()`
/// 可以按"整个进程"说话，而不必把线程表和进程表合成一张。
pub struct ThreadGroup {
    /// Thread-group ID: the PID of the leader (which is also its own TID).
    pub tgid: Pid,
    /// 阶段 8: process-group ID (`getpgid()`), shared by the whole group.
    ///
    /// A process group is a *set of processes* (typically a shell pipeline) that
    /// receives job-control signals together; `kill(-pgid, sig)` walks the
    /// process table and signals every member. Like Linux, the initial value is
    /// inherited from the parent at `fork()`/`clone()`, so a process group
    /// outlives its leader's children.
    pub pgid: Pid,
    /// Successful exec closes the parent's setpgid window.
    pub has_execed: bool,
    /// Child subreaper status is shared by all threads in the process.
    pub subreaper: bool,
    /// 阶段 8: session ID (`getsid()`).
    ///
    /// A new session is created by `setsid()`, which also makes the caller the
    /// leader of a brand-new process group in it. Sessions are the unit that a
    /// controlling terminal belongs to.
    pub sid: Pid,
    /// TIDs of members that have yet to complete exit cleanup.
    pub threads: Vec<Pid>,
    /// Set by `exit_group()`: every thread must leave user mode for good.
    pub exit_group: bool,
    /// Exit code recorded by `exit_group()` (reported to the parent once the
    /// last thread is gone).
    pub group_exit_code: i32,
    /// Fatal group status, including the core bit only after a completed write.
    pub fatal_status: u8,
    /// Signal requested in the low byte of clone flags, or SIGCHLD for fork.
    pub parent_signal: usize,
    /// Thread that created (or adopted) this child, for __WNOTHREAD.
    pub parent_tid: Pid,
    /// CPU ticks of the group (including retired threads) and of waited-for descendants.
    pub cpu_user: u64,
    /// ITIMER_VIRTUAL and ITIMER_PROF, shared by threads and cleared on fork.
    pub cpu_timers: [crate::timer::CpuTimer; 2],
    pub shared_pending: crate::cred::RtQueue,
    pub cpu_system: u64,
    pub child_user: u64,
    pub child_system: u64,
}

impl ThreadGroup {
    /// Create the group of a fresh process: a single thread (its leader).
    ///
    /// 阶段 8: the new process starts in a process group and session of its own,
    /// which is right for `init` (pgid = sid = 1) but *not* for a forked child --
    /// use [`Self::new_child`] there.
    pub fn new(tgid: Pid) -> Self {
        Self::new_child(tgid, tgid, tgid, 0, 0)
    }

    /// Create the group of a process that inherits `pgid`/`sid` from its parent.
    pub fn new_child(tgid: Pid, pgid: Pid, sid: Pid, parent_signal: usize, parent_tid: Pid) -> Self {
        Self {
            tgid,
            pgid,
            sid,
            has_execed: false,
            subreaper: false,
            threads: alloc::vec![tgid],
            exit_group: false,
            group_exit_code: 0,
            fatal_status: 0,
            parent_signal,
            parent_tid,
            cpu_user: 0,
            cpu_timers: [crate::timer::CpuTimer::default(); 2],
            shared_pending: crate::cred::RtQueue::new(),
            cpu_system: 0,
            child_user: 0,
            child_system: 0,
        }
    }

    /// Register a new thread (`clone(CLONE_THREAD)`).
    ///
    /// Duplicates are ignored so the membership stays correct even if a TID is
    /// registered twice.
    pub fn add_thread(&mut self, tid: Pid) {
        if !self.threads.contains(&tid) {
            self.threads.push(tid);
        }
    }

    /// Remove `tid` from the group; returns `true` if it was still a member.
    ///
    /// Idempotent, so a thread that exits twice (e.g. `exit_group()` followed by
    /// its own `exit`) cannot corrupt the membership count.
    pub fn remove_thread(&mut self, tid: Pid) -> bool {
        let before = self.threads.len();
        self.threads.retain(|&t| t != tid);
        self.threads.len() != before
    }

    /// `true` once every thread has left the group.
    pub fn is_empty(&self) -> bool {
        self.threads.is_empty()
    }

    /// Record the first group exit request. Members leave after cleanup.
    pub fn request_exit(&mut self, exit_code: i32) {
        if !self.exit_group {
            self.exit_group = true;
            self.group_exit_code = exit_code;
        }
    }

    /// `Some(exit_code)` when `exit_group()` doomed the group.
    pub fn exit_requested(&self) -> Option<i32> {
        if self.exit_group {
            Some(self.group_exit_code)
        } else {
            None
        }
    }
}

/// Maximum output capture buffer size (256 KB).
pub const OUTPUT_BUF_SIZE: usize = 256 * 1024;

/// Pin the executing inode across unlink, rename and fork. Kernel-injected
/// test programs have no directory entry and keep their immutable input.
#[derive(Clone, Debug)]
pub enum ExecBacking {
    File(Arc<crate::memfs::FileAccess>),
    Embedded(Arc<Vec<u8>>),
}

impl ExecBacking {
    pub fn embedded(data: &[u8]) -> Self {
        Self::Embedded(Arc::new(Vec::from(data)))
    }

    pub fn reexec(&self, cred: &crate::cred::Cred) -> AxResult<Arc<Vec<u8>>> {
        match self {
            Self::File(access) => {
                let file = &access.file;
                file.metadata().check_execute(cred)?;
                file.read_all().map(Arc::new).ok_or(AxError::NotFound)
            }
            Self::Embedded(data) => Ok(data.clone()),
        }
    }
}

/// Per-thread pending signal bitmap and the current interruptible I/O sleep.
pub struct PendingSignals {
    signals: axtask::SigSet,
    pub io_sleep: Option<IoSleep>,
    /// Reuse the thread-local timed wait across periodic nanosleeps.
    pub timed_sleep: Option<IoSleep>,
}

#[derive(Clone)]
pub struct IoSleep {
    pub queue: Arc<axtask::WaitQueue>,
    pub task: axtask::WeakTaskRef,
    pub interrupted: Arc<AtomicBool>,
}

impl Default for PendingSignals {
    fn default() -> Self {
        Self { signals: axtask::SigSet::new(), io_sleep: None, timed_sleep: None }
    }
}

impl core::ops::Deref for PendingSignals {
    type Target = axtask::SigSet;
    fn deref(&self) -> &Self::Target { &self.signals }
}

impl core::ops::DerefMut for PendingSignals {
    fn deref_mut(&mut self) -> &mut Self::Target { &mut self.signals }
}

impl PendingSignals {
    pub fn add(&mut self, signo: i32) -> bool {
        let added = self.signals.add(signo);
        self.interrupt_io();
        added
    }

    pub fn interrupt_io(&self) {
        if let Some(wait) = &self.io_sleep {
            wait.interrupted.store(true, Ordering::Release);
            if let Some(task) = wait.task.upgrade() {
                wait.queue.notify_task(false, &task);
            }
        }
    }
}

/// Process Control Block.
pub struct ProcessControlBlock {
    pub pid: Pid,
    /// Thread-group ID: the PID of the group leader.
    ///
    /// `tgid == pid` for the leader (an ordinary process). A thread created
    /// with `clone(CLONE_THREAD)` has its own TID as `pid` but shares the
    /// leader's `tgid`; `getpid()` reports the `tgid`, `gettid()` the `pid`.
    pub tgid: Pid,
    pub ppid: Pid,
    pub state: ProcessState,
    pub exit_code: i32,
    /// Signal number that terminated the process (`0` = normal `exit`).
    ///
    /// Used by [`encode_wait_status`] to report `WIFSIGNALED` to the parent.
    pub exit_signal: usize,
    pub aspace: Arc<Mutex<AddrSpace>>,
    pub ipc: Arc<crate::ipc::Namespace>,
    pub sem_undo: Option<Arc<crate::sysv_sem::UndoOwner>>,
    pub shm_attachments: Arc<Mutex<crate::sysv_shm::AttachmentSet>>,
    pub user_stack_base: VirtAddr,
    pub user_stack_size: usize,
    pub heap_base: VirtAddr,
    /// Program break (heap top).
    ///
    /// 阶段 5：the value is copied per PCB, so a thread created with
    /// `CLONE_THREAD` starts from its parent's value and later `brk()` calls are
    /// per-thread bookkeeping only. That is safe (`sys_brk` skips regions that
    /// are already mapped and `sys_mmap` searches for a free hole), it just means
    /// the heap does not grow in lock-step between threads. Sharing it through
    /// the thread group is future work.
    pub brk: VirtAddr,
    /// Highest address ever mapped by mmap/brk (used by fork to snapshot).
    /// Per-thread like [`Self::brk`].
    pub mmap_top: VirtAddr,

    /// 阶段 6：user address the kernel must clear (store `0`) and futex-wake when
    /// this **thread** exits, or `0` for "nothing to clear".
    ///
    /// Set by `set_tid_address()` or by `clone(CLONE_CHILD_CLEARTID)`; it is
    /// per-thread, exactly like Linux. This is the kernel half of
    /// `pthread_join()`: the joiner sleeps in `futex(addr, FUTEX_WAIT, tid)`
    /// and the exiting thread makes that wakeup happen (see
    /// [`crate::task::clear_child_tid`]).
    pub clear_child_tid: usize,
    /// Opaque user pointer registered by this thread with set_robust_list().
    /// A zero value means the thread has no registered robust list.
    pub robust_list_head: usize,
    pub fd_table: Arc<Mutex<FdTable>>,
    pub fs_context: Arc<Mutex<crate::memfs::FsContext>>,
    /// Path of the currently executing program (`/proc/self/exe`).
    pub exe_path: Arc<Mutex<String>>,
    pub exe_backing: Option<ExecBacking>,
    pub argv: Arc<Mutex<Vec<String>>>,
    pub children: Arc<Mutex<Vec<Pid>>>,
    /// Thread-group bookkeeping, shared (`Arc`) by every thread of the group.
    ///
    /// The leader's PCB is the one `wait4()` reports, so a process is waitable
    /// only once this group is empty (see [`ProcessManager::find_zombie_child`]).
    pub thread_group: Arc<Mutex<ThreadGroup>>,
    pub page_table_root: Arc<Mutex<u64>>,

    /// Queue the tasks of this process block on when they have to wait for a
    /// child process to change state (see `sys_wait4`).
    ///
    /// Waiter side: a parent blocked in `wait4()` waits on its **own** PCB's
    /// queue. Waker side: [`mark_exited`] notifies the queue of the exiting
    /// process' parent. It is also notified when the process itself exits, so
    /// a kernel task (e.g. the test runner) can block until `state` becomes
    /// [`ProcessState::Exited`].
    ///
    /// It is kept behind an `Arc` so waiters can clone it out of the PCB lock
    /// and block *without* holding the PCB lock.
    pub wait_queue: Arc<axtask::WaitQueue>,
    pub vfork_completion: Option<Arc<VforkCompletion>>,

    // Signal handling
    /// Signal action table (indexed by signal number - 1).
    pub signal_actions: Arc<Mutex<[SigAction; MAX_SIGNUM]>>,
    /// Signal mask (blocked signals).
    pub signal_mask: Arc<Mutex<axtask::SigSet>>,
    /// Pending signals for this process.
    /// Mask restored by rt_sigreturn after rt_sigsuspend delivers a handler.
    pub suspend_saved_mask: Option<u64>,
    pub pending_signals: Arc<Mutex<PendingSignals>>,
    /// Signal stack info.
    pub sig_stack: Arc<Mutex<SigStackInfo>>,

    // Output capture
    /// Whether to capture stdout/stderr output instead of writing to UART.
    pub capture_output: bool,
    /// Captured stdout/stderr output buffer.
    pub output_buf: Arc<Mutex<Vec<u8>>>,

    /// 维度一/二/三/六：进程模型侧的全部状态（凭证、rlimit、会话、
    /// 停机/ptrace、CPU 记账、实时信号队列）。
    ///
    /// 打包成一个结构，是为了让四处 PCB 构造点只需 `model: Default::default()`。
    pub model: ProcModel,
}

impl FdTable {
    pub fn new() -> Self {
        let mut table: Vec<Option<FdEntry>> = (0..MAX_FD).map(|_| None).collect();
        table[0] = Some(FdEntry::new(
            0, O_RDONLY, String::from("/dev/stdin"), FdKind::Stdin,
        ));
        table[1] = Some(FdEntry::new(
            1, O_WRONLY, String::from("/dev/stdout"), FdKind::Stdout,
        ));
        table[2] = Some(FdEntry::new(
            2, O_WRONLY, String::from("/dev/stderr"), FdKind::StdErr,
        ));
        Self { table, sockets: BTreeMap::new(), lock_owner: None }
    }

    /// Empty table for an exited task.
    fn detached() -> Self {
        Self { table: Vec::new(), sockets: BTreeMap::new(), lock_owner: None }
    }

    /// The lowest free descriptor number, at or above `min_fd`.
    ///
    /// `dup()` and `fcntl(F_DUPFD)` need to know the target number *before*
    /// duplicating: if the caller allocated a placeholder first, a failed
    /// duplication would leave that placeholder behind as a bogus descriptor.
    pub fn free_fd_at_least(&self, min_fd: usize, limit: usize) -> Option<usize> {
        (min_fd..limit.min(self.table.len())).find(|&i| self.table[i].is_none() && !self.sockets.contains_key(&i))
    }

    pub fn capacity(&self) -> usize { self.table.len() }

    /// Include descriptors above a subsequently lowered RLIMIT_NOFILE.
    pub fn open_fds(&self) -> impl Iterator<Item = usize> + '_ {
        self.table.iter().enumerate().filter_map(|(fd, entry)| {
            (entry.is_some() || self.sockets.contains_key(&fd)).then_some(fd)
        })
    }

    pub fn proc_link(&self, fd: usize) -> Option<String> {
        if let Some(socket) = self.sockets.get(&fd) {
            return Some(alloc::format!("socket:[{}]", socket.ino));
        }
        let entry = self.get(fd)?;
        let name = match &entry.kind {
            FdKind::PipeRead(p) | FdKind::PipeWrite(p) | FdKind::PipeReadWrite(p)
                if entry.special.is_none() => alloc::format!("pipe:[{}]", p.ino),
            FdKind::SocketPair { rx, .. } => alloc::format!("socket:[{}]", rx.ino),
            FdKind::EventFd(_) => String::from("anon_inode:[eventfd]"),
            FdKind::TimerFd(_) => String::from("anon_inode:[timerfd]"),
            FdKind::SignalFd(_) => String::from("anon_inode:[signalfd]"),
            FdKind::Epoll(_) => String::from("anon_inode:[eventpoll]"),
            _ => entry.path.clone(),
        };
        Some(name)
    }

    /// Allocate a file descriptor for a network socket.
    pub fn alloc_net_fd(&mut self, limit: usize) -> Option<usize> {
        self.free_fd_at_least(0, limit)
    }

    /// Install the shared socket and retain the descriptor's own flags.
    pub fn set_socket(&mut self, fd: usize, socket: Arc<crate::net::Socket>, flags: u32) {
        static NEXT_SOCKET_INO: AtomicU64 = AtomicU64::new(1);
        self.sockets.insert(fd, SocketFd {
            ino: NEXT_SOCKET_INO.fetch_add(1, Ordering::Relaxed),
            socket,
            flags: flags & !(O_NONBLOCK | O_APPEND),
            append: Arc::new(AtomicU32::new(flags & O_APPEND)),
        });
    }

    /// Get a socket for the given fd.
    pub fn get_socket(&self, fd: usize) -> Option<&Arc<crate::net::Socket>> {
        self.sockets.get(&fd).map(|entry| &entry.socket)
    }

    pub fn alloc_entry(&mut self, limit: usize, flags: u32, path: String, kind: FdKind) -> Option<usize> {
        // Same "lowest free number" rule as `dup()`, and the same guarantee that
        // a socket fd is never handed out twice.
        let fd = self.free_fd_at_least(0, limit)?;
        self.table[fd] = Some(FdEntry::new(fd, flags, path, kind));
        Some(fd)
    }

    /// Allocate a descriptor pinned to the filesystem selected by path resolution.
    pub fn alloc_fs_entry(
        &mut self,
        limit: usize,
        flags: u32,
        path: String,
        kind: FdKind,
        file_system: crate::memfs::FileSystem,
    ) -> Option<usize> {
        let fd = self.alloc_entry(limit, flags, path, kind)?;
        let entry = self.get_mut(fd)?;
        if matches!(entry.kind, FdKind::File) && file_system.read_link(&entry.path).is_none() {
            entry.file = file_system.open_file(&entry.path);
            if let Some((volume,rel)) = file_system.vfat_path(&entry.path) { entry.fat_file = volume.pin(&file_system,rel); }
        }
        if matches!(entry.kind, FdKind::Dir) { entry.directory_flags = file_system.directory_flags(&entry.path); }
        entry.file_system = file_system;
        Some(fd)
    }

    /// Create a pipe and return `(read_fd, write_fd)`.
    pub fn create_pipe(&mut self, limit: usize, uid: u32, privileged: bool, flags: u32) -> Option<(usize, usize)> {
        let pipe = Arc::new(MemPipe::new_pipe(uid, privileged));
        let r = self.alloc_entry(
            limit,
            O_RDONLY | (flags & !O_DIRECT), String::from("pipe:[read]"), FdKind::PipeRead(pipe.clone()),
        )?;
        let Some(w) = self.alloc_entry(
            limit,
            O_WRONLY | flags, String::from("pipe:[write]"), FdKind::PipeWrite(pipe),
        ) else {
            let _ = self.close(r);
            return None;
        };
        Some((r, w))
    }

    pub fn get(&self, fd: usize) -> Option<&FdEntry> {
        if fd < self.table.len() { self.table[fd].as_ref() } else { None }
    }

    pub fn get_mut(&mut self, fd: usize) -> Option<&mut FdEntry> {
        if fd < self.table.len() { self.table[fd].as_mut() } else { None }
    }

    pub fn record_owner(&mut self) -> usize {
        static NEXT: AtomicUsize = AtomicUsize::new(1);
        *self.lock_owner.get_or_insert_with(|| NEXT.fetch_add(1, Ordering::Relaxed))
    }

    pub fn close(&mut self, fd: usize) -> AxResult {
        if fd < self.table.len() {
            if let Some(entry) = self.table[fd].take() {
                if let (Some(owner), Some(inode)) = (self.lock_owner, entry.record_inode()) {
                    crate::record_locks::close_file(owner, inode);
                }
                Ok(())
            } else if self.sockets.remove(&fd).is_some() {
                Ok(())
            } else {
                Err(AxError::BadFileDescriptor)
            }
        } else {
            Err(AxError::BadFileDescriptor)
        }
    }

    /// `dup2()` / `dup3()`: make `new_fd` a copy of `old_fd`.
    ///
    /// 阶段 7：three details that matter once sockets and `execve()` are in play:
    ///
    /// * the copy starts with `FD_CLOEXEC` **cleared** (POSIX `dup2()`), or set
    ///   when `cloexec` is `true` (`dup3(..., O_CLOEXEC)`,
    ///   `fcntl(F_DUPFD_CLOEXEC)`);
    /// * whatever was at `new_fd` is closed first -- *including a socket*, which
    ///   lives outside `table` and would otherwise silently survive the
    ///   overwrite (the descriptor would then be both a file and a socket);
    /// * sockets can be duplicated like files: both descriptors share one
    ///   `Arc<Socket>`, so they read and write the same connection.
    pub fn dup2(&mut self, limit: usize, old_fd: usize, new_fd: usize, cloexec: bool) -> AxResult<usize> {
        if old_fd >= self.table.len() || new_fd >= limit.min(self.table.len()) {
            return Err(AxError::BadFileDescriptor);
        }
        // Refuse a bogus source before anything at `new_fd` is touched.
        if self.table[old_fd].is_none() && !self.sockets.contains_key(&old_fd) {
            return Err(AxError::BadFileDescriptor);
        }
        if old_fd == new_fd {
            return Ok(new_fd);
        }

        // Close what `new_fd` referred to (file or socket).
        let _ = self.close(new_fd);

        if let Some(entry) = self.table[old_fd].as_ref() {
            let mut copy = entry.dup_handle(new_fd);
            if cloexec {
                copy.flags |= O_CLOEXEC;
            } else {
                copy.flags &= !O_CLOEXEC;
            }
            self.table[new_fd] = Some(copy);
        } else if let Some(sock) = self.sockets.get(&old_fd) {
            let flags = if cloexec {
                sock.flags | O_CLOEXEC
            } else {
                sock.flags & !O_CLOEXEC
            };
            let socket = sock.socket.clone();
            let ino = sock.ino;
            let append = sock.append.clone();
            self.sockets.insert(new_fd, SocketFd { socket, flags, ino, append });
        }
        Ok(new_fd)
    }

    /// Raw descriptor flags of `fd` (file or socket), for `fcntl()`.
    pub fn fd_flags(&self, fd: usize) -> AxResult<u32> {
        if fd >= self.table.len() {
            return Err(AxError::BadFileDescriptor);
        }
        if let Some(entry) = self.table[fd].as_ref() {
            return Ok(entry.effective_flags());
        }
        if let Some(sock) = self.sockets.get(&fd) {
            let status = if sock.socket.is_nonblocking() { O_NONBLOCK } else { 0 };
            return Ok(O_RDWR | sock.flags | status | sock.append.load(Ordering::Acquire));
        }
        Err(AxError::BadFileDescriptor)
    }

    /// Set or clear `FD_CLOEXEC` on `fd` (`fcntl(F_SETFD, ...)`), whatever kind
    /// of descriptor it is.
    pub fn set_cloexec(&mut self, fd: usize, on: bool) -> AxResult<()> {
        if fd >= self.table.len() {
            return Err(AxError::BadFileDescriptor);
        }
        let flags = if let Some(entry) = self.table[fd].as_mut() {
            &mut entry.flags
        } else if let Some(sock) = self.sockets.get_mut(&fd) {
            &mut sock.flags
        } else {
            return Err(AxError::BadFileDescriptor);
        };
        if on {
            *flags |= O_CLOEXEC;
        } else {
            *flags &= !O_CLOEXEC;
        }
        Ok(())
    }

    /// Apply `F_SETFL`-style status flags: only `O_APPEND` and `O_NONBLOCK` may
    /// change after the descriptor was created, the access mode and `O_CLOEXEC`
    /// stay as they are (same as Linux).
    pub fn set_status_flags(&mut self, fd: usize, flags: u32) -> AxResult<()> {
        if fd >= self.table.len() {
            return Err(AxError::BadFileDescriptor);
        }
        if let Some(entry) = self.table[fd].as_mut() {
            let changeable = if matches!(entry.kind, FdKind::PipeRead(_) | FdKind::PipeWrite(_) | FdKind::PipeReadWrite(_)) {
                SHARED_STATUS_FLAGS
            } else { O_APPEND | O_NONBLOCK };
            // O_DIRECT is changeable on pipes. Preserve its open-time value on
            // other file kinds when updating the two shared mutable flags.
            let _ = entry.open_status.flags.fetch_update(Ordering::AcqRel, Ordering::Acquire, |old| {
                Some((old & !changeable) | (flags & changeable))
            });
        } else if let Some(sock) = self.sockets.get_mut(&fd) {
            sock.socket.set_nonblocking(flags & O_NONBLOCK != 0)?;
            sock.append.store(flags & O_APPEND, Ordering::Release);
        } else {
            return Err(AxError::BadFileDescriptor);
        }
        Ok(())
    }

    pub fn set_nonblocking(&mut self, fd: usize, enabled: bool) -> AxResult<()> {
        let flags = self.fd_flags(fd)? & !O_NONBLOCK;
        self.set_status_flags(fd, flags | if enabled { O_NONBLOCK } else { 0 })
    }

    /// Close every descriptor that carries `O_CLOEXEC`, returning how many were
    /// closed.
    ///
    /// 阶段 7：`execve()` is the only event that makes the flag observable --
    /// it is the "exec" in `close-on-exec`. Files, pipe ends, socketpair ends
    /// and sockets are all covered, because they share this table.
    pub fn close_on_exec(&mut self) -> usize {
        let mut closed = 0;
        for fd in 0..self.table.len() {
            let cloexec = self.table[fd]
                .as_ref()
                .is_some_and(|entry| entry.flags & O_CLOEXEC != 0)
                || self.sockets.get(&fd).is_some_and(|entry| entry.flags & O_CLOEXEC != 0);
            if cloexec {
                self.close(fd).ok();
                closed += 1;
            }
        }
        closed
    }

    /// `fork()`: copy the descriptor table.
    ///
    /// 阶段 7：sockets are inherited like every other descriptor. The child gets
    /// its own descriptor *numbers*, but they refer to the **same** socket (one
    /// shared `Arc`), so a connection the parent accepted keeps working in the
    /// child, and a socket the child closes is still open in the parent. The
    /// `CLOEXEC` flag travels with the copy, so a later `execve()` in the child
    /// closes exactly the descriptors that were marked close-on-exec.
    pub fn fork(&self) -> Self {
        let entry_size = core::mem::size_of::<Option<FdEntry>>();
        let mut new_table: Vec<Option<FdEntry>> = Vec::with_capacity(self.table.len());
        // Diagnostic: print both ranges *before* filling, so an overlapping
        // allocation is visible even when the copy itself already trips over
        // the damage.
        crate::trace_log!(
            "fdtable.fork: old=[{:#x}, {:#x}) new=[{:#x}, {:#x}) overlap={}",
            self.table.as_ptr() as usize,
            self.table.as_ptr() as usize + self.table.len() * entry_size,
            new_table.as_ptr() as usize,
            new_table.as_ptr() as usize + new_table.capacity() * entry_size,
            (new_table.as_ptr() as usize) < self.table.as_ptr() as usize + self.table.len() * entry_size
                && (self.table.as_ptr() as usize) < new_table.as_ptr() as usize + new_table.capacity() * entry_size
        );
        for e in self.table.iter() {
            new_table.push(e.as_ref().map(|entry| {
                crate::trace_log!(
                    "fdtable.fork: fd={} offptr={:#x}",
                    entry.fd,
                    Arc::as_ptr(&entry.offset) as usize
                );
                entry.dup_handle(entry.fd)
            }));
        }
        let new_sockets = self
            .sockets
            .iter()
            .map(|(&fd, entry)| {
                (
                    fd,
                    SocketFd {
                        socket: entry.socket.clone(),
                        append: entry.append.clone(),
                        ino: entry.ino,
                        flags: entry.flags,
                    },
                )
            })
            .collect();
        Self {
            lock_owner: None,
            table: new_table,
            sockets: new_sockets,
        }
    }
}

impl Drop for FdTable {
    fn drop(&mut self) {
        if let Some(owner) = self.lock_owner { crate::record_locks::close_owner(owner); }
    }
}

impl Default for FdTable {
    fn default() -> Self { Self::new() }
}

// ============================================================
// Global Process Manager
// ============================================================

/// Publish a weak scheduler handle before the thread enters its run queue.
pub fn spawn_user_task(mut task: axtask::TaskInner, pcb: &Arc<Mutex<ProcessControlBlock>>) {
    task.set_nice(pcb.lock().model.nice as isize);
    axtask::spawn_task_with(task, |task_ref| {
        axtask::inherit_fair_share(task_ref);
        let mut process = pcb.lock();
        axtask::set_task_policy(task_ref, process.model.scheduling.class());
        process.model.task_ref = Arc::downgrade(task_ref);
    });
}

pub const TASK_COMM_LEN: usize = 16;

pub fn executable_comm(path: &str) -> [u8; TASK_COMM_LEN] {
    let base = path.rsplit('/').next().unwrap_or(path).as_bytes();
    let mut name = [0; TASK_COMM_LEN];
    let size = base.len().min(TASK_COMM_LEN - 1);
    name[..size].copy_from_slice(&base[..size]);
    name
}

impl ProcessControlBlock {
    pub fn task_comm(&self) -> [u8; TASK_COMM_LEN] {
        self.model.task_comm.unwrap_or_else(|| executable_comm(&self.exe_path.lock()))
    }

    /// RLIMIT_NOFILE belongs to the calling thread group, independently of
    /// which tasks share its file table.
    pub fn nofile_limit(&self) -> usize {
        self.model.rlimits.lock().get(crate::cred::RLIMIT_NOFILE)
            .map_or(MAX_FD, |limit| usize::try_from(limit.cur).unwrap_or(usize::MAX))
    }

    pub fn clone_files(&self, share: bool) -> Arc<Mutex<FdTable>> {
        if share {
            Arc::clone(&self.fd_table)
        } else {
            Arc::new(Mutex::new(self.fd_table.lock().fork()))
        }
    }

    pub fn unshare_files(&mut self) {
        // Retain the lock owner when this task is the table's only owner.
        if Arc::strong_count(&self.fd_table) > 1 {
            self.fd_table = self.clone_files(false);
        }
    }

    /// Final status of a leader whose members have finished exit cleanup.
    pub(crate) fn wait_status(&self) -> Option<(i32, usize)> {
        if self.pid != self.tgid || self.state != ProcessState::Exited {
            return None;
        }
        let group = self.thread_group.lock();
        if !group.is_empty() {
            return None;
        }
        if group.fatal_status != 0 {
            let signal = usize::from(group.fatal_status);
            return Some((128 + (signal & 0x7f) as i32, signal));
        }
        Some(match group.exit_requested() {
            Some(code) => (code, 0),
            None => (self.exit_code, self.exit_signal),
        })
    }
}

pub enum ChildSelector {
    Any,
    Process(Pid),
    Group(Pid),
}

pub const WNOHANG: u32 = 1;
pub const WSTOPPED: u32 = 2;
pub const WEXITED: u32 = 4;
pub const WCONTINUED: u32 = 8;
pub const WNOWAIT: u32 = 0x01000000;
pub const WNOTHREAD: u32 = 0x20000000;
pub const WALL: u32 = 0x40000000;
pub const WCLONE: u32 = 0x80000000;

pub struct ChildEvent {
    pub pid: Pid,
    pub uid: u32,
    pub code: i32,
    pub status: i32,
    pub user_ticks: u64,
    pub system_ticks: u64,
}

impl ChildEvent {
    pub fn wait_status(&self) -> u32 {
        match self.code {
            1 => encode_wait_status(self.status, 0),
            2 => encode_wait_status(0, self.status as usize),
            3 => encode_wait_status(0, self.status as usize | 0x80),
            6 => CONTINUED_STATUS,
            _ => encode_stop_status(self.status as usize),
        }
    }
}

pub struct ProcessManager {
    processes: BTreeMap<Pid, Arc<Mutex<ProcessControlBlock>>>,
    /// Like the PCB table, group membership persists until reap.
    members: BTreeSet<(Pid, Pid)>,
    /// All direct parent links, including explicitly parented tasks.
    children_by_parent: BTreeSet<(Pid, Pid)>,
    next_pid: Pid,
    /// 维度一：会话表（`sid -> Session`）。
    ///
    /// 会话必须是**全系统唯一**的实体，而不是每个 PCB 各存一份 `sid` 数字：
    /// 控制终端（`ctty`）和前台进程组（`foreground`）都挂在会话上，`setsid()`
    /// 建会话、`TIOCSCTTY` 绑终端、`TIOCSPGRP` 改前台组、会话首进程退出时给
    /// 前台组发 `SIGHUP` —— 这四件事都要按 `sid` 找到同一份数据。
    sessions: BTreeMap<Pid, Arc<Mutex<Session>>>,
}

use lazyinit::LazyInit;

// Procfs resolves directories while the VFS holds the caller's PCB. Keep the
// leader names separately so lookup never nests the process table under a PCB.
static PROC_PIDS: Mutex<BTreeSet<Pid>> = Mutex::new(BTreeSet::new());

pub fn proc_pid_exists(pid: Pid) -> bool {
    PROC_PIDS.lock().contains(&pid)
}

pub fn proc_pids() -> Vec<Pid> {
    PROC_PIDS.lock().iter().copied().collect()
}

// A zombie has no userspace. Reserve its empty placeholder during startup so
// relinquishing the last live mapping never needs to allocate on the exit path.
static EXIT_SPACE: LazyInit<Arc<Mutex<AddrSpace>>> = LazyInit::new();

static PROCESS_MANAGER: LazyInit<Mutex<ProcessManager>> = LazyInit::new();

pub fn process_manager() -> &'static Mutex<ProcessManager> {
    if !PROCESS_MANAGER.is_inited() {
        PROCESS_MANAGER.init_once(Mutex::new(ProcessManager::new()));
    }
    &PROCESS_MANAGER
}

/// Initialize the process manager (call once at boot).
pub fn init_process_manager() {
    PROCESS_MANAGER.init_once(Mutex::new(ProcessManager::new()));
}

impl ProcessManager {
    /// Select and consume under the process-table lock so concurrent waiters cannot
    /// claim the same transition. WNOWAIT leaves both the event and accounting intact.
    pub fn wait_child(&mut self, parent: Pid, tid: Pid, who: &ChildSelector, flags: u32)
        -> Result<Option<ChildEvent>, axerrno::LinuxError>
    {
        let mut eligible = false;
        let mut found = None;
        for pcb in self.processes.values() {
            let mut child = pcb.lock();
            if child.ppid != parent || child.pid != child.tgid || child.pid == parent {
                continue;
            }
            let (pgid, parent_signal, parent_tid, user_ticks, system_ticks) = {
                let group = child.thread_group.lock();
                (group.pgid, group.parent_signal, group.parent_tid,
                 group.cpu_user + group.child_user, group.cpu_system + group.child_system)
            };
            if matches!(who, ChildSelector::Process(pid) if child.pid != *pid)
                || matches!(who, ChildSelector::Group(group) if pgid != *group)
                || (flags & WNOTHREAD != 0 && parent_tid != tid) {
                continue;
            }
            let traced = child.model.ptrace.tracer.is_some_and(|owner| owner == parent || owner == parent_tid || owner == tid);
            if !traced && flags & WALL == 0
                && (parent_signal != crate::task::SIGCHLD) != (flags & WCLONE != 0) {
                continue;
            }
            eligible = true;
            let event = if flags & WEXITED != 0 { child.wait_status() } else { None };
            let (code, status) = if let Some((exit, signal)) = event {
                if signal == 0 { (1, exit & 255) } else { (if signal & 0x80 != 0 { 3 } else { 2 }, (signal & 0x7f) as i32) }
            } else if (flags & WSTOPPED != 0 || traced)
                && matches!(child.state, ProcessState::Stopped | ProcessState::Traced)
                && !child.model.stop_reported {
                let signal = if child.state == ProcessState::Traced { child.model.ptrace.stop_signal } else { child.model.stop_signal };
                if signal == 0 { continue; }
                if flags & WNOWAIT == 0 {
                    child.model.stop_reported = true;
                    if child.state == ProcessState::Traced {
                        // wait consumes the stop's exit_code. A dying tracer
                        // leaves no requested signal after consuming the event.
                        child.model.ptrace.resume_signal = 0;
                    }
                }
                (if child.state == ProcessState::Traced { 4 } else { 5 }, signal as i32)
            } else if flags & WCONTINUED != 0 && child.model.continue_events != 0 {
                if flags & WNOWAIT == 0 { child.model.continue_events -= 1; }
                (6, crate::task::SIGCONT as i32)
            } else {
                continue;
            };
            found = Some(ChildEvent {
                pid: child.pid, uid: child.model.cred.uid, code, status, user_ticks, system_ticks,
            });
            break;
        }
        if let Some(event) = &found {
            if matches!(event.code, 1..=3) && flags & WNOWAIT == 0 {
                self.reap(event.pid);
                self.reap_thread_zombies(event.pid, None);
                if let Some(pcb) = self.get(parent) {
                    let parent = pcb.lock();
                    let mut group = parent.thread_group.lock();
                    group.child_user += event.user_ticks;
                    group.child_system += event.system_ticks;
                }
            }
        } else if !eligible {
            return Err(axerrno::LinuxError::ECHILD);
        }
        Ok(found)
    }

    pub fn new() -> Self {
        Self {
            processes: BTreeMap::new(),
            members: BTreeSet::new(),
            children_by_parent: BTreeSet::new(),
            next_pid: 1,
            sessions: BTreeMap::new(),
        }
    }

    /// 取（必要时创建）会话 `sid` 的共享对象。
    pub fn session_of(&mut self, sid: Pid, pgid: Pid) -> Arc<Mutex<Session>> {
        self.sessions
            .entry(sid)
            .or_insert_with(|| Arc::new(Mutex::new(Session::new(sid, pgid))))
            .clone()
    }

    pub fn lookup_session(&self, sid: Pid) -> Option<Arc<Mutex<Session>>> {
        self.sessions.get(&sid).cloned()
    }

    /// 会话里最后一个进程退出后清掉这张表项。
    pub fn drop_session_if_empty(&mut self, sid: Pid) -> bool {
        let mut empty = true;
        for pcb in self.processes.values() {
            let p = pcb.lock();
            // 锁序：PCB -> ThreadGroup，和 `on_process_exit` 一致。
            if p.state != ProcessState::Exited && p.thread_group.lock().sid == sid {
                empty = false;
                break;
            }
        }
        if empty {
            self.sessions.remove(&sid);
        }
        empty
    }

    /// 维度二：找一个"停下来的"子进程（`wait4(WUNTRACED)` 用）。
    ///
    /// 返回 `(pid, stop_signal)`。停机状态保留在 PCB 上直到被 `wait` 报告，
    /// 这样 `wait4` 的 `WNOHANG` 轮询也能看到。
    pub fn find_stopped_child(&self, ppid: Pid, want: Option<Pid>) -> Option<(Pid, usize)> {
        for (_, pcb) in &self.processes {
            let mut p = pcb.lock();
            if p.ppid == ppid
                && p.tgid == p.pid
                && matches!(p.state, ProcessState::Stopped | ProcessState::Traced)
                && !p.model.stop_reported
            {
                let sig = p.model.ptrace.stop_signal.max(p.model.stop_signal);
                if sig == 0 {
                    continue;
                }
                if want.is_some() && want != Some(p.pid) {
                    continue;
                }
                // 停机事件只报告一次：进程仍然停着，但 `wait4()` 不应该重复
                // 返回同一个事件（Linux 的 `WUNTRACED` 语义）。
                p.model.stop_reported = true;
                return Some((p.pid, sig));
            }
        }
        None
    }

    /// 维度二：有没有待报告的 `SIGCONT`（`wait4(WCONTINUED)` 用）。
    pub fn find_continued_child(&self, ppid: Pid, want: Option<Pid>) -> Option<Pid> {
        for (_, pcb) in &self.processes {
            let mut p = pcb.lock();
            if p.ppid == ppid && p.tgid == p.pid && p.model.continue_events > 0 {
                if want.is_some() && want != Some(p.pid) {
                    continue;
                }
                p.model.continue_events -= 1;
                return Some(p.pid);
            }
        }
        None
    }

    /// 不消费地检查"有没有待报告的停机事件"（`wait4` 的阻塞谓词用）。
    pub fn peek_stopped_child(&self, ppid: Pid, want: Option<Pid>) -> bool {
        self.processes.values().any(|pcb| {
            let p = pcb.lock();
            p.ppid == ppid
                && p.tgid == p.pid
                && matches!(p.state, ProcessState::Stopped | ProcessState::Traced)
                && !p.model.stop_reported
                && (want.is_none() || want == Some(p.pid))
        })
    }

    /// 不消费地检查"有没有待报告的 `SIGCONT`"。
    pub fn peek_continued_child(&self, ppid: Pid, want: Option<Pid>) -> bool {
        self.processes.values().any(|pcb| {
            let p = pcb.lock();
            p.ppid == ppid
                && p.tgid == p.pid
                && p.model.continue_events > 0
                && (want.is_none() || want == Some(p.pid))
        })
    }

    /// 维度一：孤儿该过继给谁 —— 沿父链向上找最近的 subreaper，找不到就是 init。
    ///
    /// Linux 的规则是"从 `ppid` 开始，取它的父进程，检查
    /// `PR_SET_CHILD_SUBREAPER`，第一个命中的就是收养者"。本项目不支持
    /// `subreaper` 之外的层级（namespace），所以这条链一定以 init（PID 1）
    /// 或 0 结束。
    pub fn find_subreaper(&self, ppid: Pid) -> Pid {
        let mut cur = ppid;
        let mut hops = 0;
        while cur != 0 && cur != INIT_PID && hops < 64 {
            let Some(pcb) = self.processes.get(&cur) else {
                break;
            };
            let (is_sub, next) = {
                let p = pcb.lock();
                let group = p.thread_group.lock();
                (group.subreaper && !group.threads.is_empty(), p.ppid)
            };
            if is_sub {
                return cur;
            }
            if next == cur {
                break;
            }
            cur = next;
            hops += 1;
        }
        INIT_PID
    }

    /// 维度一：会话 `sid` 的前台进程组（没有控制终端或没有前台组时返回 `None`）。
    pub fn session_foreground(&self, sid: Pid) -> Option<Pid> {
        let s = self.sessions.get(&sid)?;
        let (has_ctty, fg) = {
            let g = s.lock();
            (g.has_ctty(), g.foreground)
        };
        if has_ctty && fg != 0 {
            Some(fg)
        } else {
            None
        }
    }

    pub fn alloc_pid(&mut self) -> Pid {
        let pid = self.next_pid;
        self.next_pid += 1;
        pid
    }

    pub fn add(&mut self, pcb: Arc<Mutex<ProcessControlBlock>>) {
        let (pid, tgid, ppid) = {
            let p = pcb.lock();
            (p.pid, p.tgid, p.ppid)
        };
        if let Some(old) = self.processes.insert(pid, pcb) {
            let old = old.lock();
            self.members.remove(&(old.tgid, pid));
            self.children_by_parent.remove(&(old.ppid, pid));
        }
        self.members.insert((tgid, pid));
        self.children_by_parent.insert((ppid, pid));
        if pid == tgid {
            PROC_PIDS.lock().insert(pid);
        }
    }

    pub fn get(&self, pid: Pid) -> Option<Arc<Mutex<ProcessControlBlock>>> {
        self.processes.get(&pid).cloned()
    }

    pub fn count(&self) -> usize {
        self.processes.len()
    }

    /// Snapshot PCB references so callers can inspect them after dropping the table lock.
    pub(crate) fn pcb_snapshot(&self) -> Vec<Arc<Mutex<ProcessControlBlock>>> {
        self.processes.values().cloned().collect()
    }

    /// PCBs of every thread of the thread group `tgid` (leader included).
    ///
    /// Used by `kill()` to broadcast a process-directed signal over the whole
    /// group, and by `exit_group()` bookkeeping.
    pub fn threads_of(&self, tgid: Pid) -> Vec<(Pid, Arc<Mutex<ProcessControlBlock>>)> {
        self.members
            .range((tgid, 0)..=(tgid, Pid::MAX))
            .filter_map(|&(_, tid)| self.get(tid).map(|pcb| (tid, pcb)))
            .collect()
    }

    /// Wait queue of the thread group `tgid`, read from any of its PCBs.
    ///
    /// Every thread of a group shares the leader's queue (see `sys_clone`), so it
    /// does not matter which PCB it is taken from. Scanning instead of looking up
    /// the leader keeps the wakeup working when the leader's PCB has already been
    /// reaped and only worker threads (possibly blocked in `wait4()`) are left.
    pub fn group_wait_queue(&self, tgid: Pid) -> Option<Arc<axtask::WaitQueue>> {
        let &(_, tid) = self.members.range((tgid, 0)..=(tgid, Pid::MAX)).next()?;
        let pcb = self.get(tid)?;
        let queue = pcb.lock().wait_queue.clone();
        Some(queue)
    }

    /// 阶段 8: the process group and session a process belongs to.
    ///
    /// Both are process-level attributes (`pgid`/`sid`), so any thread of the
    /// thread group reports the same values.
    pub fn group_of(&self, pid: Pid) -> Option<(Pid, Pid)> {
        let pcb = self.processes.get(&pid)?;
        let pgid = pcb.lock().thread_group.clone();
        let ids = {
            let group = pgid.lock();
            (group.pgid, group.sid)
        };
        Some(ids)
    }

    /// 阶段 8: every live thread-group leader whose process group is `pgid`.
    ///
    /// Zombies are skipped: signalling a dead process is a no-op, and their group
    /// membership is only kept for `wait()` bookkeeping.
    pub fn pids_in_pgroup(&self, pgid: Pid) -> Vec<Pid> {
        self.processes
            .iter()
            .filter_map(|(&pid, pcb)| {
                let p = pcb.lock();
                if p.tgid != p.pid || p.state == ProcessState::Exited {
                    return None;
                }
                if p.thread_group.lock().pgid == pgid {
                    Some(pid)
                } else {
                    None
                }
            })
            .collect()
    }

    /// Snapshot task references without holding the table lock while inspecting credentials.
    pub fn task_snapshot(&self) -> Vec<Arc<Mutex<ProcessControlBlock>>> {
        self.processes.values().cloned().collect()
    }

    /// 阶段 8: every live process (thread-group leader) in the table.
    ///
    /// `kill(-1, sig)` walks this list: it signals every process the caller is
    /// allowed to signal (Linux skips `init` and the caller itself).
    pub fn all_pids(&self) -> Vec<Pid> {
        self.processes
            .iter()
            .filter_map(|(&pid, pcb)| {
                let p = pcb.lock();
                if p.tgid == p.pid && p.state != ProcessState::Exited {
                    Some(pid)
                } else {
                    None
                }
            })
            .collect()
    }

    /// 阶段 8: `true` if `pgid` is an existing process group of session `sid`.
    ///
    /// `setpgid()` refuses to move a process into a group of another session;
    /// the check is "is there any live process with that group and session".
    pub fn pgroup_in_session(&self, pgid: Pid, sid: Pid) -> bool {
        self.processes.values().any(|pcb| {
            let p = pcb.lock();
            if p.state == ProcessState::Exited {
                return false;
            }
            let group = p.thread_group.lock();
            group.pgid == pgid && group.sid == sid
        })
    }

    /// 阶段 8: find a zombie child of `ppid` that is in process group `pgid`.
    ///
    /// This is `wait4(-pgid, ...)`: "wait for any child in that group".
    pub fn find_zombie_child_in_pgroup(
        &self,
        ppid: Pid,
        pgid: Pid,
    ) -> Option<(Pid, i32, usize)> {
        for (_, pcb) in &self.processes {
            let p = pcb.lock();
            if p.ppid == ppid && p.thread_group.lock().pgid == pgid {
                if let Some((code, signal)) = p.wait_status() {
                    return Some((p.pid, code, signal));
                }
            }
        }
        None
    }

    /// Find an exited (zombie) child of `ppid`, if any.
    ///
    /// Only the group leader is waitable, once every thread has cleaned up.
    pub fn find_zombie_child(&self, ppid: Pid) -> Option<(Pid, i32, usize)> {
        for (_, pcb) in &self.processes {
            let p = pcb.lock();
            if p.ppid == ppid {
                if let Some((code, signal)) = p.wait_status() {
                    return Some((p.pid, code, signal));
                }
            }
        }
        None
    }

    /// Find the exited (zombie) child `pid` of `ppid`, if any.
    ///
    /// `pid` must be a thread-group leader (a process), see
    /// [`Self::find_zombie_child`]. Returns `(pid, exit_code, exit_signal)`.
    pub fn find_zombie_child_of(&self, ppid: Pid, pid: Pid) -> Option<(Pid, i32, usize)> {
        let pcb = self.processes.get(&pid)?;
        let p = pcb.lock();
        if p.ppid != ppid {
            return None;
        }
        p.wait_status().map(|(code, signal)| (p.pid, code, signal))
    }

    /// Remove `pid` from the process table and detach it from its parent.
    ///
    /// Dropping the PCB frees its address space, fd table and the rest of the
    /// process' resources, which is what turns a zombie into a reaped process.
    /// Returns the number of PCBs dropped (0 or 1).
    pub fn reap(&mut self, pid: Pid) -> usize {
        let Some(pcb) = self.processes.remove(&pid) else {
            return 0;
        };
        let (tgid, ppid) = {
            let task = pcb.lock();
            (task.tgid, task.ppid)
        };
        self.members.remove(&(tgid, pid));
        self.children_by_parent.remove(&(ppid, pid));
        PROC_PIDS.lock().remove(&pid);
        if ppid != pid {
            if let Some(parent) = self.processes.get(&ppid) {
                parent.lock().children.lock().retain(|&c| c != pid);
            }
        }
        1
    }

    /// Reap `root` and every zombie in its subtree.
    ///
    /// Live descendants are left alone: they are re-parented onto init when
    /// their parent exits and are collected later by
    /// [`Self::reap_zombie_children_of`] (see [`on_process_exit`]).
    pub fn reap_zombie_tree(&mut self, root: Pid) -> usize {
        // Collect the subtree first: removing entries while walking is messy.
        // `child != pid` also guards against a self-parenting entry
        // (`ppid == pid`), which would otherwise make this walk spin forever.
        let mut subtree = BTreeSet::new();
        let mut stack = Vec::new();
        stack.push(root);
        while let Some(pid) = stack.pop() {
            if subtree.insert(pid) {
                stack.extend(self.children_by_parent
                    .range((pid, 0)..=(pid, Pid::MAX))
                    .map(|&(_, child)| child));
            }
        }

        let mut reaped = 0;
        for &pid in &subtree {
            let is_zombie = self
                .processes
                .get(&pid)
                .map(|p| p.lock().wait_status().is_some())
                .unwrap_or(false);
            if is_zombie {
                reaped += self.reap(pid);
            }
        }
        // 阶段 5：线程是进程的一部分，已经退出的线程 PCB 跟着 leader 一起回收
        // （还活着的线程保留，它的任务仍在运行，`current_pcb()` 还要查表）。
        for &pid in &subtree {
            reaped += self.reap_thread_zombies(pid, None);
        }
        reaped
    }

    /// Reap the **exited** threads of the thread group `tgid`, skipping `keep`.
    ///
    /// Live threads are deliberately left alone: their task still runs and would
    /// hit a missing slot in `current_pcb()`. Threads normally free their own PCB
    /// in [`on_process_exit`]; this is the safety net used when a group is
    /// reaped as a whole (`wait4`, [`Self::reap_zombie_tree`]) or when a thread
    /// died before its leader.
    pub fn reap_thread_zombies(&mut self, tgid: Pid, keep: Option<Pid>) -> usize {
        let victims: Vec<_> = self.members
            .range((tgid, 0)..=(tgid, Pid::MAX))
            .filter_map(|&(_, tid)| {
                if tid == tgid || Some(tid) == keep { return None; }
                let exited = self.processes.get(&tid)?.lock().state == ProcessState::Exited;
                exited.then_some(tid)
            })
            .collect();

        let mut reaped = 0;
        for pid in victims {
            reaped += self.reap(pid);
        }
        reaped
    }

    /// Reap every exited **non-leader** thread PCB.
    ///
    /// Only the final sweep needs this: an exited thread frees its own PCB, so
    /// this just catches threads that outlived a leader which was reaped by its
    /// parent (their group is gone, and no one will ever wait for them).
    pub fn reap_zombie_threads(&mut self) -> usize {
        let victims: Vec<Pid> = self
            .processes
            .iter()
            .filter(|(pid, pcb)| {
                let guard = pcb.lock();
                guard.tgid != **pid && guard.state == ProcessState::Exited
            })
            .map(|(pid, _)| *pid)
            .collect();

        let mut reaped = 0;
        for pid in victims {
            reaped += self.reap(pid);
        }
        reaped
    }

    /// PIDs of the exited children of `ppid`, skipping `keep`.
    ///
    fn zombie_children(&self, ppid: Pid, keep: Option<Pid>) -> Vec<Pid> {
        self.children_by_parent.range((ppid, 0)..=(ppid, Pid::MAX))
            .filter_map(|&(_, pid)| {
                if Some(pid) == keep { return None; }
                self.processes.get(&pid)?.lock().wait_status().map(|_| pid)
            })
            .collect()
    }

    /// Reap every zombie child of `ppid`.
    ///
    /// With init alive this is the reaper's main entry point: orphans adopted
    /// by init become its children, and their zombies are collected here (see
    /// [`on_process_exit`] and [`Self::reap_orphan_zombies`]).
    pub fn reap_zombie_children_of(&mut self, ppid: Pid) -> usize {
        let mut reaped = 0;
        for pid in self.zombie_children(ppid, None) {
            reaped += self.reap(pid);
        }
        reaped
    }

    /// Reap zombie processes whose parent no longer exists (orphans).
    ///
    /// With init (PID 1) created at boot this is only a safety net: normally
    /// every orphan is adopted by init and collected by
    /// [`Self::reap_zombie_children_of`]. It still matters when init itself
    /// could not be created, or for a zombie left behind by a parent that was
    /// removed from the table without adopting (e.g. a reaped test process).
    pub fn reap_orphan_zombies(&mut self) -> usize {
        let alive: Vec<Pid> = self.processes.keys().copied().collect();
        let orphans: Vec<Pid> = self
            .processes
            .iter()
            .filter(|(pid, pcb)| {
                let guard = pcb.lock();
                guard.wait_status().is_some()
                    && **pid != guard.ppid
                    && !alive.contains(&guard.ppid)
            })
            .map(|(pid, _)| *pid)
            .collect();

        let mut reaped = 0;
        for pid in orphans {
            reaped += self.reap(pid);
        }
        reaped
    }

    /// `true` if the thread group `pid` has at least one child *process*.
    ///
    /// Threads are not children: `wait4()` waits for processes, so a group's
    /// own threads must not make it look like it has children (otherwise
    /// `wait4()` would block forever instead of returning `ECHILD`).
    pub fn has_children(&self, pid: Pid) -> bool {
        for (_, pcb) in &self.processes {
            let guard = pcb.lock();
            if guard.ppid == pid && guard.tgid == guard.pid {
                return true;
            }
        }
        false
    }
}

impl Default for ProcessManager {
    fn default() -> Self { Self::new() }
}

// ============================================================
// Process exit / wait status
// ============================================================

/// Record the exit of a process and wake up everybody waiting for it.
///
/// The PCB is **not** freed here: it stays in the process manager as a zombie
/// until its parent reaps it in `wait4()` (or, for an adopted orphan, until the
/// reaper collects it, see [`on_process_exit`]). Freeing happens in
/// [`ProcessManager::reap`].
///
/// `exit_signal` is the number of the signal that killed the process, or `0`
/// for a normal `exit()`; it is turned into a `wait` status by
/// [`encode_wait_status`].
///
/// Locking: the PCB lock is never held while `notify_all()` runs, so a waiter
/// that holds the wait-queue lock and takes the PCB lock inside its condition
/// (see `WaitQueue::wait_until`) cannot deadlock with us.
///
/// 阶段 5：`ppid` 是父**进程**的 TGID，所以线程退出时唤醒的也是父进程
/// 挂在 leader PCB 上的那个等待队列（线程共享 leader 的 `wait_queue`）。
fn mark_exited(pcb: &Arc<Mutex<ProcessControlBlock>>, exit_code: i32, exit_signal: usize, notify_signal: usize) {
    let (pid, ppid, own_wait_queue, vfork) = {
        let mut guard = pcb.lock();
        if guard.state == ProcessState::Exited {
            return;
        }
        guard.state = ProcessState::Exited;
        *guard.model.rt_pending.lock() = crate::cred::RtQueue::new();
        guard.exe_backing = None;
        guard.exit_code = exit_code;
        guard.exit_signal = exit_signal;
        (guard.pid, guard.ppid, guard.wait_queue.clone(), guard.vfork_completion.take())
    };
    // wait4 can return as soon as the parent is woken. Generate the exit
    // signal before that wake permits it to change its signal disposition.
    if notify_signal != 0 { crate::task::notify_parent_exit(ppid, notify_signal); }
    if let Some(vfork) = vfork { vfork.release(); }

    // Re-parent the surviving children onto init (PID 1): they must never stay
    // attached to a dead parent, otherwise nobody can ever reap them. This is
    // the "孤儿过继" step -- with init alive the adopted children have a real
    // parent whose queue is notified when they exit.
    if pid != INIT_PID {
        let children: Vec<Pid> = {
            let guard = pcb.lock();
            guard.children.lock().clone()
        };
        if !children.is_empty() {
            let adopter = process_manager().lock().find_subreaper(ppid);
            let init = process_manager().lock().get(adopter);
            for child_pid in children {
                // Hold the table lock across publication of both the new PPID
                // and its index, just as insertion and reap do.
                {
                    let mut pm = process_manager().lock();
                    let Some(child) = pm.get(child_pid) else { continue; };
                    let mut child = child.lock();
                    if child.ppid != pid { continue; }
                    pm.children_by_parent.remove(&(pid, child_pid));
                    pm.children_by_parent.insert((adopter, child_pid));
                    if child.model.ptrace.tracer == Some(pid) {
                        child.model.ptrace.detach();
                        if child.state == ProcessState::Traced { child.state = ProcessState::Ready; }
                    }
                    child.ppid = adopter;
                    let mut group = child.thread_group.lock();
                    group.parent_tid = adopter;
                    group.parent_signal = crate::task::SIGCHLD;
                }
                if let Some(init_pcb) = init.as_ref() {
                    let init_guard = init_pcb.lock();
                    let mut list = init_guard.children.lock();
                    // Keep the list duplicate-free: children created with
                    // `ppid: INIT_PID` may already have been registered.
                    if !list.contains(&child_pid) {
                        list.push(child_pid);
                    }
                    drop(list);
                    drop(init_guard);
                }
            }
        }
    }

    // Wake the parent blocked in `wait4()`: the queue is cloned out of the PCB
    // lock so that no lock at all is held while notifying. 阶段 5：队列按线程组
    // 取（组内线程共享同一个队列），所以即使 leader 的 PCB 已经被回收，只
    // 剩下 worker 线程在等，也不会丢掉唤醒。
    let parent_queue = process_manager().lock().group_wait_queue(ppid);
    if let Some(wq) = parent_queue {
        wq.notify_all(true);
    }
    // Also wake waiters of *our own* exit (e.g. the kernel test runner).
    own_wait_queue.notify_all(true);

    // 维度一：会话首进程退出 → 给控制终端的前台进程组发 `SIGHUP`。
    //
    // 这是"关掉终端，前台作业全部收到 SIGHUP"的机制，`nohup` 就是把这个
    // 信号设成 `SIG_IGN`。没有控制终端（`ctty == None`）时会话不算"挂断"，
    // 什么都不发。
    //
    // 维度二：顺带处理**孤儿停止组** —— 组里如果还有 `Stopped` 的成员，
    // 它们已经没有"能收到 `SIGCONT` 的父进程"了，内核必须替它们恢复，
    // 否则这些进程会永久停在 `Stopped` 且无法被回收。
    let (sid, is_leader) = {
        let guard = pcb.lock();
        let group = guard.thread_group.lock();
        (group.sid, guard.tgid == guard.pid)
    };
    if is_leader && pid == sid {
        let fg = process_manager().lock().session_foreground(sid);
        if let Some(fg) = fg {
            let targets = process_manager().lock().pids_in_pgroup(fg);
            for t in targets {
                if t != pid {
                    crate::task::send_signal_to_group(t, crate::task::SIGHUP);
                }
            }
            let targets = process_manager().lock().pids_in_pgroup(fg);
            for t in targets {
                if crate::task::group_has_stopped_member(t) {
                    axlog::warn!(
                        "[kernel] orphaned stopped group {} resumed (session {} leader died)",
                        fg, sid
                    );
                    crate::task::continue_group(t);
                }
            }
        }
        process_manager().lock().drop_session_if_empty(sid);
    }

    crate::trace_log!(
        "exit: pid{} marked Exited code={} sig={}, parent={}",
        pid, exit_code, exit_signal, ppid
    );
}

/// Everything the kernel has to do when a process exits ("exit hook").
///
/// 阶段 5：退出的是**一个线程**，不是整个 PCB 语义上的进程。顺序很关键：
///
/// 1. 先把本线程从线程组里摘掉（`ThreadGroup::remove_thread`）。`wait4()`
///    只报告"组已清空"的 leader（见 [`ProcessManager::find_zombie_child`]），
///    所以必须**先**让组变空、**再**发布退出状态，否则最后一个线程的唤醒会
///    丢失：等待者被唤醒后看到组还没空，重新睡下，而之后就没有人再通知它了。
/// 2. [`mark_exited`] 记录状态、过继孤儿并唤醒父进程（对线程来说 `ppid` 就是
///    父进程的 TGID，所以线程退出同样能唤醒真正在 `wait4()` 的父进程）；
/// 3. 线程（`pid != tgid`）不可被 `wait4()`，所以立刻回收自己的 PCB；
///    leader 若还有线程活着，就保持僵尸状态（它保存着退出码），由最后一个
///    线程收尾；
/// 4. 整个组都死光后跑回收器：init 名下的僵尸（除了正在退出的这个）立即回收。
///
/// 调用点：`task::exit_current_and_run_next*()`，即 `sys_exit`、
/// `sys_exit_group`（先记录组退出请求）和
/// 致命信号路径。
///
/// Locking: `mark_exited` releases every lock before it notifies, and the
/// reaping below only touches the process table plus PCB locks of *zombies*
/// (nothing can be waiting on those).
/// Consume the exiting task's PCB reference while its kernel stack is active.
pub fn on_process_exit(pcb: Arc<Mutex<ProcessControlBlock>>, exit_code: i32, exit_signal: usize) {
    let (pid, tgid, group, fd_table, attachments, aspace, undo) = {
        let mut guard = pcb.lock();
        crate::task::release_current_thread_trap_page(&guard);
        let fd_table = core::mem::replace(
            &mut guard.fd_table,
            Arc::new(Mutex::new(FdTable::detached())),
        );
        let attachments = core::mem::take(&mut guard.shm_attachments);
        guard.ipc = crate::ipc::initial();
        let aspace = core::mem::replace(&mut guard.aspace, Arc::clone(&EXIT_SPACE));
        (guard.pid, guard.tgid, guard.thread_group.clone(), fd_table, attachments, aspace, guard.sem_undo.take())
    };
    // Release this task's ownership before reporting exit. CLONE_FILES peers
    // retain the table until the last owning task releases its reference.
    drop(fd_table);
    #[cfg(target_arch = "riscv64")]
    if let Ok(space) = Arc::try_unwrap(aspace) {
        // The trampoline switched to the kernel root before handling the exit.
        // Every task sharing this mm holds an owning Arc until it has left
        // userspace. Exclusive ownership therefore rules out another user CPU.
        unsafe { space.into_inner().retire_inactive(); }
    }
    #[cfg(not(target_arch = "riscv64"))]
    drop(aspace);
    if let Some(undo) = undo { undo.exiting(tgid); }
    attachments.lock().record_owner(tgid as i32);
    drop(attachments);

    // Step 1: leave the thread group *before* publishing the exit status.
    let (was_member, remaining, group_tgid) = {
        let mut tg = group.lock();
        let was = tg.remove_thread(pid);
        if tg.threads.is_empty() { tg.shared_pending = crate::cred::RtQueue::new(); }
        (was, tg.threads.len(), tg.tgid)
    };
    // Sanity: the PCB's `tgid` and its group must agree (阶段 5 invariant).
    debug_assert_eq!(group_tgid, tgid, "PCB tgid does not match its thread group");
    crate::trace_log!(
        "exit: tid{} (tgid{}) left thread group (member={}, {} thread(s) left)",
        pid,
        group_tgid,
        was_member,
        remaining
    );

    // Step 2: record the status, adopt orphans, wake the parent.
    let parent_signal = group.lock().parent_signal;
    let notify_signal = if was_member && remaining == 0 { parent_signal } else { 0 };
    mark_exited(&pcb, exit_code, exit_signal, notify_signal);

    if pid == INIT_PID {
        // Init never exits; if it ever did there would be nobody to adopt its
        // children, and this path must not try to reap itself.
        return;
    }

    // Step 3a: a thread is not waitable -- nobody would ever reap it, and its
    // task is this very task, which `axtask::exit()` is about to drop.
    if tgid != pid {
        process_manager().lock().reap(pid);
        crate::trace_log!(
            "exit: thread tid{} reaped itself ({} pcb(s) left), {} thread(s) in group",
            pid,
            process_manager().lock().count(),
            remaining
        );
        if remaining == 0 {
            // The last thread of the group is gone: the leader's zombie just
            // became waitable, so give the reaper a chance to collect it when
            // the parent is init.
            let reaped = reap_init_zombies(None);
            crate::trace_log!(
                "exit: last thread of group {} gone, reaper reaped {} zombie(s)",
                tgid,
                reaped
            );
        }
        return;
    }

    // Step 3b: the leader is gone but the process still lives -- keep its PCB
    // (it carries the exit status) and let the last thread finish the job.
    if remaining != 0 {
        crate::trace_log!(
            "exit: leader pid{} of group {} left while {} thread(s) still run, not reaped yet",
            pid,
            tgid,
            remaining
        );
        return;
    }

    // Step 4: the whole group is dead -> reap what init is responsible for.
    let adopted = reap_init_zombies(Some(pid));
    let threads = {
        let mut pm = process_manager().lock();
        pm.reap_thread_zombies(tgid, Some(pid))
    };

    crate::trace_log!(
        "exit: pid{} reaper reaped {} adopted zombie(s) + {} thread pcb(s), {} pcb(s) left",
        pid,
        adopted,
        threads,
        process_manager().lock().count()
    );
}

/// Reaper sweep: free the zombies that **init** is responsible for, skipping
/// `keep`.
///
/// Orphans re-parented onto init (see [`mark_exited`]) end up here, and so does
/// a test process whose parent is init.
fn reap_init_zombies(keep: Option<Pid>) -> usize {
    let mut pm = process_manager().lock();
    let adopted = pm.zombie_children(INIT_PID, keep);
    let mut reaped = 0;
    for zombie in adopted {
        reaped += pm.reap(zombie);
    }
    reaped
}

/// Linux clears a registered child-TID word only when another task still
/// uses the address space. PID groups alone miss CLONE_VM without CLONE_THREAD.
pub(crate) fn has_vm_peer(tid: Pid, aspace: &Arc<Mutex<AddrSpace>>) -> bool {
    // The current PCB and its exit hook each hold a reference.
    if Arc::strong_count(aspace) <= 2 { return false; }
    let peers: Vec<_> = process_manager().lock().processes.iter()
        .filter(|(id, _)| **id != tid).map(|(_, pcb)| pcb.clone()).collect();
    peers.into_iter().any(|pcb| {
        let guard = pcb.lock();
        guard.state != ProcessState::Exited && Arc::ptr_eq(&guard.aspace, aspace)
    })
}

/// Register `child_pid` on the children list of the thread-group leader `tgid`.
///
/// 阶段 5：孩子属于"进程"，不属于碰巧调用 `fork()`/`clone()` 的那个线程。
/// 每个线程都有自己的 PCB，但只有 leader 的 `children` 是权威的：`wait4()`
/// 和 [`mark_exited`] 的孤儿过继都在 leader 上工作。列表去重，所以重复登记
/// （例如线程、leader 先后登记）不会让同一个孩子出现两次。
pub fn register_child_of_leader(tgid: Pid, child_pid: Pid) {
    let leader = process_manager().lock().get(tgid);
    if let Some(leader_pcb) = leader {
        let leader_guard = leader_pcb.lock();
        let mut list = leader_guard.children.lock();
        if !list.contains(&child_pid) {
            list.push(child_pid);
        }
    }
}

/// Request group termination. Each member stays registered through cleanup.
/// Returns the number of threads that still have to finish exiting.
pub fn request_group_exit(tgid: Pid, exit_code: i32) -> usize {
    let Some(leader) = process_manager().lock().get(tgid) else {
        return 0;
    };
    let group = leader.lock().thread_group.clone();
    let alive = {
        let mut tg = group.lock();
        let alive = tg.threads.len();
        tg.request_exit(exit_code);
        alive
    };

    if alive > 1 {
        let threads = process_manager().lock().threads_of(tgid);
        for (_, member) in threads {
            member.lock().pending_signals.lock().interrupt_io();
        }
    }

    crate::trace_log!(
        "exit_group: tgid{} requested exit code={}, {} thread(s) to stop",
        tgid,
        exit_code,
        alive
    );
    alive
}

/// Encode a process exit status in the format expected by `wait`/`wait4`.
///
/// * normal exit: `(code & 0xff) << 8`, so `status & 0x7f == 0`
///   (`WIFEXITED(status)` is true and `WEXITSTATUS(status) == code & 0xff`);
/// * killed by signal: `signum & 0x7f`, so `status & 0x7f != 0`
///   (`WIFSIGNALED(status)` is true and `WTERMSIG(status) == signum`).
///
/// Preserve the core bit supplied by wait_status after a successful core write.
pub fn encode_wait_status(exit_code: i32, exit_signal: usize) -> u32 {
    if exit_signal != 0 {
        (exit_signal as u32) & 0xff
    } else {
        ((exit_code as u32) & 0xff) << 8
    }
}

/// 维度二：`WIFSTOPPED(status)` 为真的编码（低 8 位 `0x7f`，次 8 位是停止信号）。
///
/// 与 glibc 的 `status & 0xff == 0x7f` 判定一致，`WSTOPSIG` 取 `status >> 8`。
pub fn encode_stop_status(signum: usize) -> u32 {
    (((signum as u32) & 0xff) << 8) | 0x7f
}

/// 维度二：`WIFCONTINUED(status)` 为真的编码（`0xffff`）。
pub const CONTINUED_STATUS: u32 = 0xffff;

/// 维度二：这条 status 是不是"停下来了"（而不是退出/继续）。
pub fn is_stop_status(status: u32) -> bool {
    status & 0xff == 0x7f && status != CONTINUED_STATUS
}

// ============================================================
// User space layout (runtime functions, not const)
// ============================================================

pub mod layout {
    use memory_addr::{PAGE_SIZE_4K, VirtAddr, VirtAddrRange};

    pub fn user_space_base() -> VirtAddr { VirtAddr::from_usize(0x0) }
    pub fn user_space_top() -> VirtAddr { VirtAddr::from_usize(0x40_0000_0000) }
    pub fn user_space_size() -> usize { user_space_top().as_usize() - user_space_base().as_usize() }
    pub fn user_stack_top() -> VirtAddr { VirtAddr::from_usize(0x3F00_0000) }
    pub const USER_STACK_SIZE: usize = 0x100_000;
    pub fn user_heap_base() -> VirtAddr { VirtAddr::from_usize(0x4000_0000) }
    /// Start of the arena `mmap(NULL, ..)` allocations come from.
    ///
    /// Like Linux, the `mmap()` arena and the `brk()` heap grow towards each
    /// other from two different places instead of sharing one bump pointer:
    /// the interpreter reserves its libraries (`libc.so.6` and friends) with
    /// `mmap(NULL)` *before* the program grows its heap, and a reservation that
    /// lands right above `brk` would make the heap unusable (the reserve is
    /// only readable/executable, so the first store into the heap faults).
    pub fn user_mmap_base() -> VirtAddr { VirtAddr::from_usize(0x1000_0000) }
    /// End (exclusive) of the `mmap(NULL, ..)` arena.
    pub fn user_mmap_top() -> VirtAddr { user_stack_top() - USER_STACK_SIZE }
    pub fn trap_context_base() -> VirtAddr { VirtAddr::from_usize(0x3FFF_E000) }
    pub fn sigtrampoline() -> VirtAddr { VirtAddr::from_usize(0x3FFF_D000) }

    const THREAD_TRAP_CONTEXT_TOP: usize = 0x3F80_0000;
    const THREAD_TRAP_CONTEXT_SLOTS: usize = 0x800;

    pub fn thread_trap_range() -> VirtAddrRange {
        let end = VirtAddr::from_usize(THREAD_TRAP_CONTEXT_TOP + PAGE_SIZE_4K);
        VirtAddrRange { start: end - THREAD_TRAP_CONTEXT_SLOTS * PAGE_SIZE_4K, end }
    }

    /// Reserved virtual ranges, in ascending address order.
    pub fn reserved_memory() -> [VirtAddrRange; 3] {
        [
            thread_trap_range(),
            VirtAddrRange {
                start: sigtrampoline(),
                end: trap_context_base() + PAGE_SIZE_4K,
            },
            VirtAddrRange {
                start: VirtAddr::from_usize(crate::config::TRAMPOLINE),
                end: user_space_top(),
            },
        ]
    }

    pub fn overlaps_reserved_memory(start: VirtAddr, end: VirtAddr) -> bool {
        let range = VirtAddrRange { start, end };
        reserved_memory().iter().any(|reserved| reserved.overlaps(range))
    }
}

// ============================================================
// Process creation helpers
// ============================================================

use axhal::paging::MappingFlags;

/// Create the init process (PID = [`INIT_PID`]).
///
/// Two flavours, selected by `elf_data`:
/// * `None` -- a **kernel-resident init**: a normal PCB with an empty address
///   space and *no* task attached. It never runs, but it exists as the parent
///   of every test process and as the adoption target / reaper for orphans
///   (see [`on_process_exit`] and [`ProcessManager::reap_zombie_children_of`]).
///   This is what `main()` creates at boot.
/// * `Some(..)` -- a real user-mode init loaded from an ELF binary. The PCB is
///   fully set up (program, stack, trap-context and sigreturn pages); the
///   caller is still responsible for spawning the task that runs it.
///
/// This must be the first caller of `alloc_pid()`, otherwise init does not get
/// PID 1; use [`ensure_init_process`] to create it idempotently.
pub fn create_init_process(
    elf_data: Option<&[u8]>,
) -> AxResult<Arc<Mutex<ProcessControlBlock>>> {
    let pid = process_manager().lock().alloc_pid();
    if pid != INIT_PID {
        axlog::warn!(
            "create_init_process: init got PID {} instead of {}; create it before any other process",
            pid,
            INIT_PID
        );
    }

    let mut aspace = axmm::new_user_aspace(
        layout::user_space_base(),
        layout::user_space_size(),
    )?;

    if !EXIT_SPACE.is_inited() {
        let empty = axmm::new_user_aspace(layout::user_space_base(), layout::user_space_size())?;
        EXIT_SPACE.init_once(Arc::new(Mutex::new(empty)));
    }

    // Only a user-mode init needs a loaded program plus the trap-context and
    // sigreturn pages; the kernel-resident init has no task and never traps.
    let heap_base = match elf_data {
        Some(data) => {
            // Map trampoline code into user address space
            crate::trap::map_trampoline_to_user(&mut aspace);

            let (entry_point, _stack_top, heap_base) = crate::elf_loader::load_elf(
                data,
                &mut aspace,
                layout::user_stack_top(),
                layout::USER_STACK_SIZE,
            )?;

            // Unmap any existing mappings at trap_context_base and sigtrampoline
            // that may have been inherited from kernel via copy_mappings_from.
            let _ = aspace.unmap(layout::trap_context_base(), 4096);
            let _ = aspace.unmap(layout::sigtrampoline(), 4096);

            // Map the trap context page
            aspace.map_alloc(
                layout::trap_context_base(),
                4096,
                MappingFlags::READ | MappingFlags::WRITE,
                true,
            )?;

            // Map the sigreturn trampoline page and write the sigreturn code.
            // RISC-V: `li a7, 139; ecall`
            // LoongArch64: `addi.d $a7, $zero, 139; syscall 0`
            aspace.map_alloc(
                layout::sigtrampoline(),
                4096,
                MappingFlags::READ | MappingFlags::EXECUTE | MappingFlags::USER,
                true,
            )?;
            // 跳板机器码由架构层提供**唯一**一份（`crate::trap::sigreturn_trampoline`）。
            // 以前这里、`test_elf_runner.rs` 和 `syscall.rs` 的 `execve` 里
            // 各抄了一份，其中 `execve` 那份写死了 RISC-V 字节 —— 龙芯上任何
            // 走 `execve` + 信号处理函数（`SA_RESTORER`）的程序都会在跳板里
            // 执行 RISC-V 指令而 SIGILL。
            aspace.write(layout::sigtrampoline(), &crate::trap::sigreturn_trampoline())?;

            // Initialize trap context in user space
            #[cfg(has_user_trap)]
            {
                let trap_ctx = crate::trap::TrapContext::app_init_context(
                    entry_point.as_usize(),
                    layout::user_stack_top().as_usize(),
                    axmm::kernel_page_table_root().as_usize(),
                    0,
                    crate::trap::trap_handler as usize,
                );
                aspace.write(layout::trap_context_base(), unsafe {
                    core::slice::from_raw_parts(
                        &trap_ctx as *const _ as *const u8,
                        core::mem::size_of::<crate::trap::TrapContext>(),
                    )
                })?;
            }

            heap_base
        }
        // Kernel-resident init: no program, so the heap starts empty.
        None => layout::user_heap_base(),
    };

    let page_table_root = aspace.page_table_root().as_usize() as u64;

    // 维度一：init 自己也是一个会话（sid = 1），并登记进全局会话表 ——
    // 这样 `getsid(1)`、`/proc/1/status` 的 Sid 和"会话首进程退出发
    // SIGHUP"这条链路对 init 同样成立。
    let init_session = process_manager().lock().session_of(pid, pid);
    let mut init_model = ProcModel::fresh(pid, pid, 0);
    init_model.session = init_session;

    let pcb = Arc::new(Mutex::new(ProcessControlBlock {
        pid,
        // Init is its own thread group: it is `ppid == 0` and has no threads.
        tgid: pid,
        ppid: 0,
        state: ProcessState::Ready,
        exit_code: 0,
        exit_signal: 0,
        aspace: Arc::new(Mutex::new(aspace)),
        ipc: crate::ipc::initial(),
        sem_undo: None,
        shm_attachments: Arc::default(),
        user_stack_base: VirtAddr::from_usize(
            layout::user_stack_top().as_usize() - layout::USER_STACK_SIZE
        ),
        user_stack_size: layout::USER_STACK_SIZE,
        heap_base,
        brk: heap_base,
        mmap_top: heap_base,
        // 阶段 6：init has no user program, so it never has a tid word to clear.
        clear_child_tid: 0,
        robust_list_head: 0,
        fd_table: Arc::new(Mutex::new(FdTable::new())),
        fs_context: Arc::new(Mutex::new(crate::memfs::FsContext::new("/"))),
        exe_path: Arc::new(Mutex::new(String::from("/init"))),
        exe_backing: elf_data.map(ExecBacking::embedded),
        argv: Arc::new(Mutex::new(Vec::new())),
        children: Arc::new(Mutex::new(Vec::new())),
        thread_group: Arc::new(Mutex::new(ThreadGroup::new(pid))),
        page_table_root: Arc::new(Mutex::new(page_table_root)),
        signal_actions: Arc::new(Mutex::new([SigAction::default(); MAX_SIGNUM])),
        signal_mask: Arc::new(Mutex::new(axtask::SigSet::new())),
        pending_signals: Arc::new(Mutex::new(Default::default())),
        suspend_saved_mask: None,
        sig_stack: Arc::new(Mutex::new(SigStackInfo::default())),
        wait_queue: Arc::new(axtask::WaitQueue::new()),
        vfork_completion: None,
        capture_output: false,
        output_buf: Arc::new(Mutex::new(Vec::new())),
        model: init_model,
    }));

    // [non-UTF-8 comment removed]
    axlog::warn!(
        "Process Heap Initialization: pid={}, heap_base={:#x}, initial_brk={:#x}, stack_base={:#x}, stack_size={}",
        pid,
        heap_base.as_usize(),
        heap_base.as_usize(),
        layout::user_stack_top().as_usize() - layout::USER_STACK_SIZE,
        layout::USER_STACK_SIZE
    );

    process_manager().lock().add(pcb.clone());

    // 阶段 4：init 是唯一一个 `ppid == 0` 的进程，它要么是一个内核常驻的
    // 回收者（无任务），要么是一个真正运行的用户 init。
    crate::trace_log!(
        "init: pid{} created ({})",
        pid,
        if elf_data.is_some() {
            "user mode, task not spawned yet"
        } else {
            "kernel-resident reaper, no task"
        }
    );

    Ok(pcb)
}

/// Create init (PID [`INIT_PID`]) if it does not exist yet.
///
/// Idempotent: returns the existing PCB when init is already there. It must be
/// called before any other process is created so that `alloc_pid()` really
/// hands PID 1 to init -- `main()` creates it right before the test suites run,
/// and `test_elf_runner::run_elf_test()` calls it defensively.
pub fn ensure_init_process() -> AxResult<Arc<Mutex<ProcessControlBlock>>> {
    if let Some(existing) = process_manager().lock().get(INIT_PID) {
        return Ok(existing);
    }
    create_init_process(None)
}

