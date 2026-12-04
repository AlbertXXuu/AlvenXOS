

//! Process management module for multi-process support.
//!
//! This module implements the Process Control Block (PCB), process manager,
//! and related data structures needed to extend ArceOS from a unikernel
//! to a multi-process system supporting fork/execve/wait/exit.

extern crate alloc;

use alloc::{
    collections::{BTreeMap, VecDeque},
    string::String,
    sync::Arc,
    vec::Vec,
};
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use axmm::AddrSpace;
use axstd::sync::Mutex;
use memory_addr::VirtAddr;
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

/// Shared byte buffer used by a pipe end.
pub struct MemPipe {
    pub buffer: Mutex<VecDeque<u8>>,
    pub readers: AtomicUsize,
    pub writers: AtomicUsize,
}

impl MemPipe {
    pub fn new() -> Self {
        Self {
            buffer: Mutex::new(VecDeque::new()),
            readers: AtomicUsize::new(1),
            writers: AtomicUsize::new(1),
        }
    }
}

impl core::fmt::Debug for MemPipe {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("MemPipe")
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
    /// Bidirectional AF_UNIX socketpair endpoint.
    SocketPair { rx: Arc<MemPipe>, tx: Arc<MemPipe> },
    /// 维度四：`eventfd(2)` —— 一个能被 `poll`/`epoll` 等的 64 位计数器。
    EventFd(Arc<EventFdObj>),
    /// 维度四：`timerfd(2)` —— 到点后可读的定时器。
    TimerFd(Arc<TimerFdObj>),
    /// 维度四：`signalfd(2)` —— 把信号变成可读的 fd。
    SignalFd(Arc<SignalFdObj>),
    /// 维度四：`epoll(7)` 实例（兴趣列表 + 水平触发）。
    Epoll(Arc<EpollObj>),
}

/// `eventfd(2)` 的内核对象：`write` 加、`read` 取走并清零（或 `semaphore`
/// 模式每次减 1）。
#[derive(Debug)]
pub struct EventFdObj {
    pub counter: AtomicU64,
    /// `EFD_SEMAPHORE`：读一次减 1，而不是一次性取走全部。
    pub semaphore: bool,
}

/// `timerfd(2)` 的内核对象。
///
/// 时间是单调时钟毫秒数；`next_ms == 0` 表示"没有武装"。`read` 返回自上
/// 一次读取以来到期的次数（这就是 `timerfd` 的全部语义）。
#[derive(Debug)]
pub struct TimerFdObj {
    pub clockid: i32,
    pub interval_ms: AtomicU64,
    pub next_ms: AtomicU64,
    /// 已经到期但还没被 `read` 取走的次数。
    pub expirations: AtomicU64,
}

/// `signalfd(2)` 的内核对象：只保存关心的信号掩码，真正的 pending 数据还是
/// 从 PCB 的 `pending_signals` / `model.rt_pending` 里取。
#[derive(Debug)]
pub struct SignalFdObj {
    pub mask: AtomicU64,
}

/// `epoll` 实例：一条 `(fd, events, data)` 的兴趣列表。
#[derive(Debug)]
pub struct EpollObj {
    pub entries: Mutex<Vec<(usize, u32, u64)>>,
}


/// File descriptor table for a process.
pub struct FdTable {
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
    /// 维度三：`RLIMIT_NOFILE` 的软限制。
    ///
    /// 放在 fd 表里而不是每次去翻 PCB，是因为 `alloc_entry` 是唯一的分配
    /// 入口，检查放这里才不会有"漏网的分配路径"。`prlimit64` 改限制时同步
    /// 写回这里，于是 `RLIMIT_NOFILE=4` 之后第 5 次 `open` 真的返回 `EMFILE`。
    pub limit: usize,
}

/// A socket file descriptor: the socket plus its descriptor flags.
///
/// Only `O_CLOEXEC` and `O_NONBLOCK` are meaningful here. An `Arc` is shared by
/// every descriptor that refers to the same socket (a `dup()`ed socket, and the
/// inheriting child of a `fork()`), so bytes written through one descriptor are
/// visible through all of them -- exactly the "same open file description"
/// semantics sockets have on Linux.
///
/// `O_CLOEXEC` is fully honoured (`execve()` closes such a socket). `O_NONBLOCK`
/// is recorded so that `fcntl(F_GETFL)` reports what the program asked for, but
/// the socket operations in [`crate::net`] are synchronous, so it does not change
/// their behaviour.
pub struct SocketFd {
    pub socket: Arc<crate::net::Socket>,
    /// Descriptor flags (`O_CLOEXEC`, `O_NONBLOCK`).
    pub flags: u32,
}

/// A single file descriptor entry.
#[derive(Debug, Clone)]
pub struct FdEntry {
    pub fd: usize,
    pub flags: u32,
    pub path: String,
    pub offset: Arc<Mutex<u64>>,
    pub kind: FdKind,
}

// ---------------------------------------------------------------------------
// Diagnostic: fd-table watchdog.
//
// A process spends most of its life with only a handful of descriptors, so the
// tail of its 1024-entry table must stay `None` forever. If a tail entry turns
// into `Some(..)`, somebody overwrote the table's 72 KiB heap block, and we
// want to know which syscall did it -- the crash it causes later (usually a
// fault inside the allocator) is far away from the actual bug.
// ---------------------------------------------------------------------------
const WATCH_SLOTS: usize = 256;

static WATCHED_TABLES: Mutex<[(usize, usize); WATCH_SLOTS]> = Mutex::new([(0, 0); WATCH_SLOTS]);
static WATCH_CURSOR: AtomicUsize = AtomicUsize::new(0);

fn watch_table(ptr: usize, len: usize) {
    // Deliberately *not* wrapping around: the tables registered first are the
    // long-lived ones (init, the shell, the test process), and those are the
    // ones we want to keep an eye on.
    let idx = WATCH_CURSOR.fetch_add(1, Ordering::Relaxed);
    if idx >= WATCH_SLOTS {
        return;
    }
    WATCHED_TABLES.lock()[idx] = (ptr, len);
}

/// Called at every syscall entry: verifies that the tail entries of every
/// registered fd table are still `None`.
///
/// `Option<FdEntry>` is niche-optimised, so this only reads one word per slot
/// and never dereferences a (possibly already corrupted) pointer.
pub fn fd_table_watchdog(sys_num: usize) {
    let mut tables = WATCHED_TABLES.lock();
    for i in 0..WATCH_SLOTS {
        let (ptr, len) = tables[i];
        if ptr == 0 || len < 2 {
            continue;
        }
        // Sample a few slots spread over the table: a corrupted block is
        // usually overwritten in one go, but the damage may not reach the very
        // last entry.
        let probes = [
            len - 1,
            len - 2,
            len * 3 / 4,
            len / 2,
            len / 4,
            64,
            32,
            24,
        ];
        for &probe in probes.iter() {
            if probe >= len {
                continue;
            }
            let entry = unsafe { &*((ptr as *const Option<FdEntry>).add(probe)) };
            if entry.is_some() {
                axlog::error!(
                    "fd table {:#x} (len {}) corrupted: slot {} is Some (before syscall {})",
                    ptr,
                    len,
                    probe,
                    sys_num
                );
                tables[i] = (0, 0);
                break;
            }
        }
    }
}

impl FdEntry {
    pub fn new(fd: usize, flags: u32, path: String, kind: FdKind) -> Self {
        Self {
            fd,
            flags,
            path,
            offset: Arc::new(Mutex::new(0)),
            kind,
        }
    }

    /// Duplicate this descriptor, bumping pipe endpoint reference counts.
    pub fn dup_handle(&self, fd: usize) -> Self {
        match &self.kind {
            FdKind::PipeRead(p) => {
                p.readers.fetch_add(1, Ordering::Relaxed);
            }
            FdKind::PipeWrite(p) => {
                p.writers.fetch_add(1, Ordering::Relaxed);
            }
            FdKind::SocketPair { rx, tx } => {
                rx.readers.fetch_add(1, Ordering::Relaxed);
                tx.writers.fetch_add(1, Ordering::Relaxed);
            }
            _ => {}
        }
        Self {
            fd,
            flags: self.flags,
            path: self.path.clone(),
            offset: self.offset.clone(),
            kind: self.kind.clone(),
        }
    }

    pub fn release_handle(&self) {
        match &self.kind {
            FdKind::PipeRead(p) => {
                p.readers.fetch_sub(1, Ordering::Relaxed);
            }
            FdKind::PipeWrite(p) => {
                p.writers.fetch_sub(1, Ordering::Relaxed);
            }
            FdKind::SocketPair { rx, tx } => {
                rx.readers.fetch_sub(1, Ordering::Relaxed);
                tx.writers.fetch_sub(1, Ordering::Relaxed);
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
    /// 阶段 8: session ID (`getsid()`).
    ///
    /// A new session is created by `setsid()`, which also makes the caller the
    /// leader of a brand-new process group in it. Sessions are the unit that a
    /// controlling terminal belongs to.
    pub sid: Pid,
    /// TIDs of the threads that have **not** finished exiting yet, leader
    /// first. `is_empty()` therefore means "the whole process is dead".
    ///
    /// [`Self::request_exit`] clears the list: once `exit_group()` ran the group
    /// is doomed as a whole, so the leader becomes waitable immediately instead
    /// of waiting for a thread that may be stuck in a blocking syscall.
    pub threads: Vec<Pid>,
    /// Set by `exit_group()`: every thread must leave user mode for good.
    pub exit_group: bool,
    /// Exit code recorded by `exit_group()` (reported to the parent once the
    /// last thread is gone).
    pub group_exit_code: i32,
}

impl ThreadGroup {
    /// Create the group of a fresh process: a single thread (its leader).
    ///
    /// 阶段 8: the new process starts in a process group and session of its own,
    /// which is right for `init` (pgid = sid = 1) but *not* for a forked child --
    /// use [`Self::new_child`] there.
    pub fn new(tgid: Pid) -> Self {
        Self::new_child(tgid, tgid, tgid)
    }

    /// Create the group of a process that inherits `pgid`/`sid` from its parent.
    pub fn new_child(tgid: Pid, pgid: Pid, sid: Pid) -> Self {
        Self {
            tgid,
            pgid,
            sid,
            threads: alloc::vec![tgid],
            exit_group: false,
            group_exit_code: 0,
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

    /// Ask every thread of the group to exit with `exit_code`.
    ///
    /// The membership list is cleared right away: `exit_group()` dooms the whole
    /// group, so "the process is dead" becomes true immediately. That keeps a
    /// parent blocked in `wait4()` from hanging forever on a thread that is
    /// stuck inside a blocking syscall and therefore never reaches the trap
    /// handler. The doomed threads still clean up their own PCBs when they die
    /// (see `on_process_exit`).
    pub fn request_exit(&mut self, exit_code: i32) {
        self.exit_group = true;
        self.group_exit_code = exit_code;
        self.threads.clear();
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
    /// 阶段 5（exit / reap 竞态）：本 PCB 的任务已经跑完自己的退出路径、马上就
    /// 会被 `axtask` 丢弃 —— 它不会再执行任何内核代码，也不会再碰自己的 PCB。
    ///
    /// 由 [`finish_exit`] 在 [`on_process_exit`] 的**最后一步**置位，并且
    /// "能不能把这个 PCB 从进程表里摘掉"一律以它为准（见
    /// [`ProcessManager::reap`]）。原因是 `exit_group()` 会**提前**把 leader 标成
    /// [`ProcessState::Exited`]（好让阻塞在 `wait4()` 里的父进程立刻拿到状态），
    /// 于是父进程的回收动作完全可能落在 leader 的任务仍在运行的那一刻：这时把
    /// PCB 摘掉，该任务回到内核态后 `current_pcb()` 就查不到自己了（panic），
    /// 或者它继续用一张已经被 `wait4` 删掉的 PCB 做记账。
    pub task_gone: bool,
    /// 阶段 5（exit / reap 竞态）：已经有人"认领"了本 PCB 的退出状态（父进程的
    /// `wait4()` 或某个 reaper 调用过 [`ProcessManager::reap`]），但当时
    /// [`Self::task_gone`] 还是 `false`，所以真正摘表的动作被推迟到本任务自己的
    /// 退出路径末尾（[`finish_exit`]）。
    ///
    /// 语义上它表示"退出状态已经报告过、PCB 已交给自己清理"，所以
    /// `wait4()` / `waitpid()` 的匹配函数与 [`ProcessManager::has_children`] 都会
    /// 跳过这类 PCB：同一个僵尸不能被报告两次，否则父进程会凭空多收到一个
    /// 子进程退出事件。
    pub reap_pending: bool,
    pub aspace: Arc<Mutex<AddrSpace>>,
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
    pub fd_table: Arc<Mutex<FdTable>>,
    pub cwd: Arc<Mutex<String>>,
    /// Path of the currently executing program (`/proc/self/exe`).
    pub exe_path: Arc<Mutex<String>>,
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

    // Signal handling
    /// Signal action table (indexed by signal number - 1).
    pub signal_actions: Arc<Mutex<[SigAction; MAX_SIGNUM]>>,
    /// Signal mask (blocked signals).
    pub signal_mask: Arc<Mutex<axtask::SigSet>>,
    /// Pending signals for this process.
    pub pending_signals: Arc<Mutex<axtask::SigSet>>,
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
        let fdtable = Self { table, sockets: BTreeMap::new(), limit: MAX_FD };
        fdtable.register_watchdog();
        fdtable
    }

    /// Diagnostic hook: remembers this table so the syscall entry watchdog can
    /// notice if some other allocation starts writing into it.
    pub fn register_watchdog(&self) {
        watch_table(self.table.as_ptr() as usize, self.table.len());
    }

    /// The lowest free descriptor number, at or above `min_fd`.
    ///
    /// `dup()` and `fcntl(F_DUPFD)` need to know the target number *before*
    /// duplicating: if the caller allocated a placeholder first, a failed
    /// duplication would leave that placeholder behind as a bogus descriptor.
    pub fn free_fd_at_least(&self, min_fd: usize) -> Option<usize> {
        (min_fd..MAX_FD).find(|&i| self.table[i].is_none() && !self.sockets.contains_key(&i))
    }

    /// Allocate a file descriptor for a network socket.
    pub fn alloc_net_fd(&mut self) -> Option<usize> {
        self.free_fd_at_least(0)
    }

    /// Install `socket` at `fd` with the given descriptor flags
    /// (`O_CLOEXEC` for `SOCK_CLOEXEC`, `O_NONBLOCK` for `SOCK_NONBLOCK`).
    pub fn set_socket(&mut self, fd: usize, socket: Arc<crate::net::Socket>, flags: u32) {
        self.sockets.insert(fd, SocketFd { socket, flags });
    }

    /// Get a socket for the given fd.
    pub fn get_socket(&self, fd: usize) -> Option<&Arc<crate::net::Socket>> {
        self.sockets.get(&fd).map(|entry| &entry.socket)
    }

    pub fn alloc_entry(&mut self, flags: u32, path: String, kind: FdKind) -> Option<usize> {
        // 维度三：`RLIMIT_NOFILE` 真正生效（以前是无限分配，直到内存耗尽）。
        let used = self.table.iter().filter(|e| e.is_some()).count() + self.sockets.len();
        if used >= self.limit {
            return None;
        }
        // Same "lowest free number" rule as `dup()`, and the same guarantee that
        // a socket fd is never handed out twice.
        let fd = self.free_fd_at_least(0)?;
        self.table[fd] = Some(FdEntry::new(fd, flags, path, kind));
        Some(fd)
    }

    /// Create a pipe and return `(read_fd, write_fd)`.
    pub fn create_pipe(&mut self) -> Option<(usize, usize)> {
        let pipe = Arc::new(MemPipe::new());
        let r = self.alloc_entry(
            O_RDONLY, String::from("pipe:[read]"), FdKind::PipeRead(pipe.clone()),
        )?;
        let w = self.alloc_entry(
            O_WRONLY, String::from("pipe:[write]"), FdKind::PipeWrite(pipe),
        )?;
        Some((r, w))
    }

    pub fn get(&self, fd: usize) -> Option<&FdEntry> {
        if fd < MAX_FD { self.table[fd].as_ref() } else { None }
    }

    pub fn get_mut(&mut self, fd: usize) -> Option<&mut FdEntry> {
        if fd < MAX_FD { self.table[fd].as_mut() } else { None }
    }

    pub fn close(&mut self, fd: usize) -> AxResult {
        if fd < MAX_FD {
            if let Some(entry) = self.table[fd].take() {
                entry.release_handle();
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
    pub fn dup2(&mut self, old_fd: usize, new_fd: usize, cloexec: bool) -> AxResult<usize> {
        if old_fd >= MAX_FD || new_fd >= MAX_FD {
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
        if let Some(old) = self.table[new_fd].take() {
            old.release_handle();
        }
        self.sockets.remove(&new_fd);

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
            self.sockets.insert(new_fd, SocketFd { socket, flags });
        }
        Ok(new_fd)
    }

    /// Raw descriptor flags of `fd` (file or socket), for `fcntl()`.
    pub fn fd_flags(&self, fd: usize) -> AxResult<u32> {
        if fd >= MAX_FD {
            return Err(AxError::BadFileDescriptor);
        }
        if let Some(entry) = self.table[fd].as_ref() {
            return Ok(entry.flags);
        }
        if let Some(sock) = self.sockets.get(&fd) {
            // A socket is always open for reading and writing, so report
            // `O_RDWR` on top of the descriptor flags it was created with.
            return Ok(O_RDWR | sock.flags);
        }
        Err(AxError::BadFileDescriptor)
    }

    /// Set or clear `FD_CLOEXEC` on `fd` (`fcntl(F_SETFD, ...)`), whatever kind
    /// of descriptor it is.
    pub fn set_cloexec(&mut self, fd: usize, on: bool) -> AxResult<()> {
        if fd >= MAX_FD {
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
        const CHANGEABLE: u32 = O_APPEND | O_NONBLOCK;
        let current = if let Some(entry) = self.table[fd].as_mut() {
            &mut entry.flags
        } else if let Some(sock) = self.sockets.get_mut(&fd) {
            &mut sock.flags
        } else {
            return Err(AxError::BadFileDescriptor);
        };
        *current = (*current & !CHANGEABLE) | (flags & CHANGEABLE);
        Ok(())
    }

    /// Close every descriptor that carries `O_CLOEXEC`, returning how many were
    /// closed.
    ///
    /// 阶段 7：`execve()` is the only event that makes the flag observable --
    /// it is the "exec" in `close-on-exec`. Files, pipe ends, socketpair ends
    /// and sockets are all covered, because they share this table.
    pub fn close_on_exec(&mut self) -> usize {
        let mut closed = 0;
        for fd in 0..MAX_FD {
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
                        flags: entry.flags,
                    },
                )
            })
            .collect();
        let fdtable = Self {
            table: new_table,
            sockets: new_sockets,
            limit: self.limit,
        };
        fdtable.register_watchdog();
        fdtable
    }
}

impl Default for FdTable {
    fn default() -> Self { Self::new() }
}

// ============================================================
// Global Process Manager
// ============================================================

pub struct ProcessManager {
    processes: BTreeMap<Pid, Arc<Mutex<ProcessControlBlock>>>,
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
    pub fn new() -> Self {
        Self { processes: BTreeMap::new(), next_pid: 1, sessions: BTreeMap::new() }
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
                (p.model.subreaper, p.ppid)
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
        let pid = pcb.lock().pid;
        self.processes.insert(pid, pcb);
    }

    pub fn get(&self, pid: Pid) -> Option<Arc<Mutex<ProcessControlBlock>>> {
        self.processes.get(&pid).cloned()
    }

    pub fn count(&self) -> usize {
        self.processes.len()
    }

    /// PCBs of every thread of the thread group `tgid` (leader included).
    ///
    /// Used by `kill()` to broadcast a process-directed signal over the whole
    /// group, and by `exit_group()` bookkeeping.
    pub fn threads_of(&self, tgid: Pid) -> Vec<(Pid, Arc<Mutex<ProcessControlBlock>>)> {
        self.processes
            .iter()
            .filter(|(_, pcb)| pcb.lock().tgid == tgid)
            .map(|(pid, pcb)| (*pid, pcb.clone()))
            .collect()
    }

    /// Wait queue of the thread group `tgid`, read from any of its PCBs.
    ///
    /// Every thread of a group shares the leader's queue (see `sys_clone`), so it
    /// does not matter which PCB it is taken from. Scanning instead of looking up
    /// the leader keeps the wakeup working when the leader's PCB has already been
    /// reaped and only worker threads (possibly blocked in `wait4()`) are left.
    pub fn group_wait_queue(&self, tgid: Pid) -> Option<Arc<axtask::WaitQueue>> {
        let pcb = self
            .processes
            .values()
            .find(|pcb| pcb.lock().tgid == tgid)?;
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
            if p.ppid == ppid
                && p.tgid == p.pid
                && p.state == ProcessState::Exited
                && !p.reap_pending
                && p.thread_group.lock().is_empty()
                && p.thread_group.lock().pgid == pgid
            {
                return Some((p.pid, p.exit_code, p.exit_signal));
            }
        }
        None
    }

    /// Find an exited (zombie) child of `ppid`, if any.
    ///
    /// Only a **thread-group leader** is a waitable child, and only once every
    /// thread of its group has exited -- like Linux, `wait()` does not return
    /// while the child still has runnable threads (`exit_group()` marks the
    /// leader [`ProcessState::Exited`] right away, the report waits for the
    /// group to empty). Threads themselves are never reported here; their PCBs
    /// are freed by [`on_process_exit`].
    ///
    /// 阶段 5（exit / reap 竞态）：[`ProcessControlBlock::reap_pending`] 的僵尸
    /// 已被某个 `wait4()` 报告过（它的任务还没离场，见 [`ProcessManager::reap`]），
    /// 这里必须跳过，否则同一个孩子会被报告两次。
    pub fn find_zombie_child(&self, ppid: Pid) -> Option<(Pid, i32, usize)> {
        for (_, pcb) in &self.processes {
            let p = pcb.lock();
            if p.ppid == ppid
                && p.tgid == p.pid
                && p.state == ProcessState::Exited
                && !p.reap_pending
                && p.thread_group.lock().is_empty()
            {
                return Some((p.pid, p.exit_code, p.exit_signal));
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
        if p.ppid == ppid
            && p.tgid == p.pid
            && p.state == ProcessState::Exited
            && !p.reap_pending
            && p.thread_group.lock().is_empty()
        {
            Some((p.pid, p.exit_code, p.exit_signal))
        } else {
            None
        }
    }

    /// Remove `pid` from the process table and detach it from its parent.
    ///
    /// Dropping the PCB frees its address space, fd table and the rest of the
    /// process' resources, which is what turns a zombie into a reaped process.
    /// Returns the number of PCBs dropped (0 or 1).
    ///
    /// 阶段 5（exit / reap 竞态）：只有当 PCB 的任务已经跑完退出路径
    /// （[`ProcessControlBlock::task_gone`]）时才真正摘表。
    ///
    /// `exit_group()` 为了不让父进程的 `wait4()` 卡在一个死不了的线程上，
    /// 会**提前**把 leader 标成 [`ProcessState::Exited`] 并清空线程组，于是父进程
    /// 完全可能在 leader 的任务仍在运行（甚至正好停在 `exit_group()` 的 syscall
    /// 里）的那一刻就来回收它。这时摘表有两个后果，都是 panic：
    ///
    /// * 该任务回到内核态后 `current_pcb()`（按 PID 查表）查不到自己；
    /// * 它继续用一张已经从表里消失的 PCB 做退出记账，而它的 fd 表、地址空间
    ///   可能已经被这里 `drop` 掉了。
    ///
    /// 所以这种情况只登记 [`ProcessControlBlock::reap_pending`]，真正摘表交给
    /// 任务自己在退出路径的最后一步做（[`finish_exit`]）。同一路保护也覆盖了
    /// "父进程回收得比线程自己退出还早"以及"reaper 扫到还没离场的 task"。
    pub fn reap(&mut self, pid: Pid) -> usize {
        let Some(pcb) = self.processes.get(&pid).cloned() else {
            return 0;
        };
        {
            let mut guard = pcb.lock();
            if !guard.task_gone {
                guard.reap_pending = true;
                return 0;
            }
        }
        self.reap_now(pid)
    }

    /// Unconditional removal, used once [`ProcessControlBlock::task_gone`] is set.
    fn reap_now(&mut self, pid: Pid) -> usize {
        let Some(pcb) = self.processes.remove(&pid) else {
            return 0;
        };
        let ppid = pcb.lock().ppid;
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
        let mut subtree = Vec::new();
        let mut stack = Vec::new();
        stack.push(root);
        while let Some(pid) = stack.pop() {
            if !subtree.contains(&pid) {
                subtree.push(pid);
            }
            for (child, pcb) in &self.processes {
                if *child != pid && !subtree.contains(child) && pcb.lock().ppid == pid {
                    stack.push(*child);
                }
            }
        }

        let mut reaped = 0;
        for &pid in &subtree {
            let is_zombie = self
                .processes
                .get(&pid)
                .map(|p| p.lock().state == ProcessState::Exited)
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
        let victims: Vec<Pid> = self
            .processes
            .iter()
            .filter(|(pid, pcb)| {
                if Some(**pid) == keep {
                    return false;
                }
                let guard = pcb.lock();
                guard.tgid == tgid && guard.state == ProcessState::Exited
            })
            .map(|(pid, _)| *pid)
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
    /// Only the process table is scanned (the `children` list of a PCB is just
    /// a hint), so children that were adopted or created with `ppid` set
    /// directly are found as well.
    fn zombie_children(&self, ppid: Pid, keep: Option<Pid>) -> Vec<Pid> {
        self.processes
            .iter()
            .filter(|(pid, pcb)| {
                if Some(**pid) == keep {
                    return false;
                }
                let guard = pcb.lock();
                // Only a leader is a child process; an exited *thread* carries
                // the group's `ppid` as well and must not be collected here.
                guard.ppid == ppid && guard.tgid == guard.pid && guard.state == ProcessState::Exited
            })
            .map(|(pid, _)| *pid)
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
                guard.state == ProcessState::Exited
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
    ///
    /// 阶段 5（exit / reap 竞态）：已经把退出状态交出去的僵尸
    /// （[`ProcessControlBlock::reap_pending`]）不算，否则 `wait4()` 会在"状态
    /// 已经报告过、PCB 还等着自己的任务离场"的窗口里又等一个不可能再来的
    /// 通知。
    pub fn has_children(&self, pid: Pid) -> bool {
        for (_, pcb) in &self.processes {
            let guard = pcb.lock();
            if guard.ppid == pid && guard.tgid == guard.pid && !guard.reap_pending {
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
pub fn mark_exited(pcb: &Arc<Mutex<ProcessControlBlock>>, exit_code: i32, exit_signal: usize) {
    let (pid, ppid, own_wait_queue) = {
        let mut guard = pcb.lock();
        // 阶段 5：`exit_group()` 会先替 leader 记一次状态，leader 自己的退出路径
        // 随后还会再走到这里；第一次记录的状态优先，后者不得覆盖。
        if guard.state == ProcessState::Exited {
            return;
        }
        guard.state = ProcessState::Exited;
        guard.exit_code = exit_code;
        guard.exit_signal = exit_signal;
        (guard.pid, guard.ppid, guard.wait_queue.clone())
    };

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
            // Resolve every PCB *first*: the process-table lock is released
            // before any PCB lock is taken (see `snapshot_pcbs`).
            //
            // 维度一：收养者不一定是 init —— 沿父链最近的
            // `PR_SET_CHILD_SUBREAPER` 进程优先（`systemd --user`、
            // `containerd-shim` 这类"中间层 reaper"靠的就是它）。
            let adopter = process_manager().lock().find_subreaper(ppid);
            let init = process_manager().lock().get(adopter);
            for (child_pid, child) in snapshot_pcbs(&children) {
                child.lock().ppid = adopter;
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
///    （`exit_group()` 已经清空过列表时这里返回 `false` 且 `remaining == 0`，
///    那条路径本来就该当作"组已死"处理。）
/// 2. [`mark_exited`] 记录状态、过继孤儿并唤醒父进程（对线程来说 `ppid` 就是
///    父进程的 TGID，所以线程退出同样能唤醒真正在 `wait4()` 的父进程）；
/// 3. 线程（`pid != tgid`）不可被 `wait4()`，所以它自己负责把自己的 PCB 从
///    进程表里摘掉；leader 若还有线程活着，就保持僵尸状态（它保存着退出码），由
///    最后一个线程收尾；
/// 4. 整个组都死光后跑回收器：init 名下的僵尸（除了正在退出的这个）立即回收；
/// 5. **最后**才调用 [`finish_exit`]：置位 `task_gone` 并把 PCB 交出去。在这之前
///    任何 [`ProcessManager::reap`] 都只能登记 `reap_pending` —— 因为本任务还在
///    运行，还要用这张 PCB（这就是"`exit_group()` 提前宣布死亡"与"父进程回收"
///    之间的竞态，见 [`ProcessManager::reap`] 的说明）。
///
/// 调用点：`task::exit_current_and_run_next*()`，即 `sys_exit`、
/// `sys_exit_group`（通过 [`request_group_exit`] 标记 leader 后再走到这里）和
/// 致命信号路径。
///
/// Locking: `mark_exited` releases every lock before it notifies, and the
/// reaping below only touches the process table plus PCB locks of *zombies*
/// (nothing can be waiting on those).
pub fn on_process_exit(pcb: &Arc<Mutex<ProcessControlBlock>>, exit_code: i32, exit_signal: usize) {
    let (pid, tgid, group) = {
        let guard = pcb.lock();
        (guard.pid, guard.tgid, guard.thread_group.clone())
    };

    // Step 1: leave the thread group *before* publishing the exit status.
    let (was_member, remaining, group_tgid) = {
        let mut tg = group.lock();
        let was = tg.remove_thread(pid);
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
    mark_exited(pcb, exit_code, exit_signal);

    if pid == INIT_PID {
        // Init never exits; if it ever did there would be nobody to adopt its
        // children, and this path must not try to reap itself.
        finish_exit(pcb);
        return;
    }

    // Step 3a: a thread is not waitable -- nobody would ever wait for it, so it
    // owns the last reference to its PCB and frees it itself (step 5).
    if tgid != pid {
        crate::trace_log!(
            "exit: thread tid{} is leaving ({} thread(s) left in group {}), its own task frees the pcb",
            pid,
            remaining,
            tgid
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
        finish_exit(pcb);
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
        finish_exit(pcb);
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

    // Step 5: hand the PCB over (this is what makes it collectable at all).
    finish_exit(pcb);
}

/// Hand the PCB of the exiting task over to the reaper.
///
/// 阶段 5（exit / reap 竞态）：退出路径的**最后一步**（紧接着就是
/// `axtask::exit()`）。这里才置位 [`ProcessControlBlock::task_gone`]，意思是
/// "本任务的事情全做完了，此后不会再访问这张 PCB"。
///
/// 在此之前 [`ProcessManager::reap`] 一律拒绝把这张 PCB 从进程表里摘掉，只会
/// 记下 [`ProcessControlBlock::reap_pending`]：`exit_group()` 会提前把 leader
/// 标成 `Exited`（好让卡在阻塞系统调用上的线程不至于让父进程的 `wait4()` 永久
/// 挂起），所以父进程完全可能在本任务还在 `exit_group()` 里面时就认领了退出
/// 状态。那时摘表会让本任务回到内核态后 `current_pcb()` 查不到自己 —— 正是
/// "跑大量测试时偶发 panic"的那类竞态。
///
/// 三条规则：
///
/// * 线程（`tgid != pid`）永远不会被 `wait4()` 报告，所以它必须自己回收自己的
///   PCB，否则每次 `pthread_exit()` 都会漏一张；
/// * leader 的僵尸是 `wait4()` 的回报对象，默认留在表里等父进程回收；
/// * 但如果它已经被认领过（`reap_pending`，状态早已报告给父进程），那就由本
///   函数替父进程完成摘表，避免 PCB 泄漏、也避免同一个僵尸被报告两次。
fn finish_exit(pcb: &Arc<Mutex<ProcessControlBlock>>) {
    let (pid, is_leader, reap_pending) = {
        let mut guard = pcb.lock();
        guard.task_gone = true;
        (guard.pid, guard.tgid == guard.pid, guard.reap_pending)
    };

    if is_leader && !reap_pending {
        // Stay a zombie: `wait4()` still has to report this exit.
        return;
    }

    let removed = process_manager().lock().reap(pid);
    crate::trace_log!(
        "exit: tid{} handed over its pcb (claimed earlier={}, removed={})",
        pid,
        reap_pending,
        removed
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

/// Look up the PCBs of `pids`.
///
/// The process-table lock is dropped when this function returns, so callers can
/// take PCB locks afterwards without holding the table lock (`wait4`,
/// `wait_until` conditions and the test runner all take PCB locks in their
/// predicates).
fn snapshot_pcbs(pids: &[Pid]) -> Vec<(Pid, Arc<Mutex<ProcessControlBlock>>)> {
    let pm = process_manager().lock();
    pids.iter()
        .filter_map(|&pid| pm.get(pid).map(|pcb| (pid, pcb)))
        .collect()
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

/// Ask every thread of the current thread group to leave user mode for good.
///
/// This is what `sys_exit_group()` (libc's `exit()`) calls. It
/// 1. marks the group ([`ThreadGroup::request_exit`]); every thread of the group
///    then exits as soon as it goes through the trap handler again (see
///    `task::pending_group_exit_code()`);
/// 2. marks the **leader** exited with `exit_code`. Because step 1 also empties
///    the membership list, the group counts as dead right away, so a parent
///    blocked in `wait4()` gets the status even if some thread is stuck in a
///    blocking syscall and never returns to the trap handler (that thread then
///    dies -- and frees its own PCB -- whenever it does come back).
///
/// `mark_exited` is idempotent, so the leader may record its own status again
/// when its exit path reaches [`on_process_exit`].
///
/// 阶段 5（exit / reap 竞态）：`caller` 是发起 `exit_group()` 的那个线程自己的
/// PCB，线程组和退出码都从它身上取，**不再**按 `tgid` 去进程表里找 leader：
///
/// * 发起者一定活着（它正在执行这个系统调用），所以线程组 `Arc` 一定拿得到；
///   旧写法一旦 leader 的 PCB 已被父进程回收（`exit_group()` 会把组清空，
///   父进程的 `wait4()` 于是立刻可以回收 leader），worker 线程的
///   `exit_group()` 就会静默变成空操作，组里其它线程继续跑，进程永远不死。
/// * leader 的 PCB 仍可能已经在表里消失，那只是说明状态早就报告给父进程了，
///   不需要（也不能）再标一次。
///
/// Returns the number of threads that still have to die (for logging).
pub fn request_group_exit(
    caller: &Arc<Mutex<ProcessControlBlock>>,
    exit_code: i32,
) -> usize {
    let (tgid, group, is_leader) = {
        let guard = caller.lock();
        (guard.tgid, guard.thread_group.clone(), guard.tgid == guard.pid)
    };
    let alive = {
        let mut tg = group.lock();
        let alive = tg.threads.len();
        tg.request_exit(exit_code);
        alive
    };

    if is_leader {
        mark_exited(caller, exit_code, 0);
    } else if let Some(leader) = process_manager().lock().get(tgid) {
        // Mark the leader so `wait4()` sees a zombie; a missing leader just
        // means its status was already consumed by the parent.
        mark_exited(&leader, exit_code, 0);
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
/// The core-dump bit (`0x80`) is not reported because no core is written.
pub fn encode_wait_status(exit_code: i32, exit_signal: usize) -> u32 {
    if exit_signal != 0 {
        (exit_signal as u32) & 0x7f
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
    use memory_addr::VirtAddr;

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
        // Init is kernel-resident: it has no task of its own, so nothing can
        // ever be running on its PCB. That makes it collectable in principle
        // (nobody ever reaps it, but the flag also tells `finish_exit`'s
        // reaping rule the truth).
        task_gone: true,
        reap_pending: false,
        aspace: Arc::new(Mutex::new(aspace)),
        user_stack_base: VirtAddr::from_usize(
            layout::user_stack_top().as_usize() - layout::USER_STACK_SIZE
        ),
        user_stack_size: layout::USER_STACK_SIZE,
        heap_base,
        brk: heap_base,
        mmap_top: heap_base,
        // 阶段 6：init has no user program, so it never has a tid word to clear.
        clear_child_tid: 0,
        fd_table: Arc::new(Mutex::new(FdTable::new())),
        cwd: Arc::new(Mutex::new(String::from("/"))),
        exe_path: Arc::new(Mutex::new(String::from("/init"))),
        argv: Arc::new(Mutex::new(Vec::new())),
        children: Arc::new(Mutex::new(Vec::new())),
        thread_group: Arc::new(Mutex::new(ThreadGroup::new(pid))),
        page_table_root: Arc::new(Mutex::new(page_table_root)),
        signal_actions: Arc::new(Mutex::new([SigAction::default(); MAX_SIGNUM])),
        signal_mask: Arc::new(Mutex::new(axtask::SigSet::new())),
        pending_signals: Arc::new(Mutex::new(axtask::SigSet::new())),
        sig_stack: Arc::new(Mutex::new(SigStackInfo::default())),
        wait_queue: Arc::new(axtask::WaitQueue::new()),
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

