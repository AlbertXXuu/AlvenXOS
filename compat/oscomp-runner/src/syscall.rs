
//! System call dispatch and implementation.
//!
//! This module provides the syscall dispatcher and implementations for
//! fork, execve, wait/waitpid, exit, clone, brk, mmap, and basic I/O.
//!
//! # The syscall interface, in four parts
//!
//! 1. **Dispatch by number** -- [`syscall_dispatch`] is one `match` over the
//!    asm-generic numbers (`SYS_*` below; riscv64 and loongarch64 share them),
//!    fed from the trap handlers with all six argument registers. It returns
//!    the raw value for `a0`, not an `AxResult`, because the return convention
//!    is part of the ABI. An unknown number is answered with `ENOSYS` (never a
//!    panic, never a silent 0) so that glibc's optional-syscall probing
//!    (`clone3`, `statx`, `rseq`, ...) falls back cleanly. That warning is
//!    rate-limited: a probe inside a loop must not flood the serial console.
//!
//! 2. **Argument validation** -- file descriptors go through [`fd_entry_of`]
//!    (a bad fd is `EBADF`, not a panic), `iovcnt` is capped at `IOV_MAX`,
//!    lengths that are about to be page-rounded are checked for overflow, a
//!    file `mmap` offset must be page-aligned, `clone` rejects flags it cannot
//!    honour (`CLONE_PIDFD`), and `setpriority`/`sched_*`/`futex` validate their
//!    enum-like arguments. Anything a user register can make overflow is
//!    checked before it reaches `axmm`.
//!
//! 3. **User memory copies** -- no syscall touches a raw user pointer. Reads
//!    and writes go through [`crate::uaccess`] (`copy_from_user`,
//!    `copy_to_user`, `read_c_string`, `read_c_string_array`), which validates
//!    the `[ptr, ptr + len)` range, caps `count` at `MAX_RW_COUNT` and returns
//!    `EFAULT` instead of letting a wrapped range panic inside `memory_addr`.
//!    The helpers near the I/O section ([`read_user_vec`], [`write_user_bytes`],
//!    [`read_user_string`], [`write_user_u32`], [`read_cstr_array`]) are thin
//!    wrappers that keep the call sites readable.
//!
//! 4. **errno convention** -- errors come back as `-errno`, mapped through
//!    [`LinuxError`] rather than `AxError::code()` (the latter is ArceOS's
//!    internal `AxErrorKind` numbering, where e.g. `NoSuchProcess` is 25 --
//!    `ENOTTY` in Linux). [`linux_err`] builds an `AxError` for errnos that have
//!    no matching `AxErrorKind` (`ECHILD`, `EPERM`, `ENAMETOOLONG`, ...). The
//!    success arm reports a success value that lands in `-4095 ..= -1`, the
//!    range glibc decodes as an error.

extern crate alloc;

use alloc::{collections::BTreeMap, string::String, sync::{Arc, Weak}, vec::Vec};
use axerrno::{AxError, AxResult, LinuxError};
use axmm::AddrSpace;
use memory_addr::{PAGE_SIZE_4K, PageIter4K, VirtAddr, VirtAddrRange};
use lazyinit::LazyInit;
use axstd::sync::Mutex;
use core::sync::atomic::{AtomicU64, AtomicUsize};

use crate::epoll::{Epoll, EpollTarget, EPOLLET, EPOLLONESHOT};
use crate::memfs;
use crate::net::SocketPoll;
use crate::process::{
    self, FdKind, FdTable, Pid, ProcessControlBlock, ProcessState,
    layout, O_RDONLY, O_WRONLY, O_RDWR, O_CREAT, O_TRUNC, O_CLOEXEC, O_DIRECTORY,
    O_EXCL, O_APPEND, AT_FDCWD,
};
use core::sync::atomic::Ordering;
use crate::trap::TrapContext;

mod memory_order;

// ============================================================
// RISC-V Syscall Numbers
// ============================================================

// I/O
pub const SYS_READ:       usize = 63;
pub const SYS_WRITE:      usize = 64;
pub const SYS_READV:      usize = 65;
pub const SYS_WRITEV:     usize = 66;
pub const SYS_PREAD64:    usize = 67;
pub const SYS_PWRITE64:   usize = 68;
pub const SYS_PREADV:     usize = 69;
pub const SYS_PWRITEV:    usize = 70;
pub const SYS_SENDFILE:   usize = 71;
pub const SYS_VMSPLICE:   usize = 75;
pub const SYS_SPLICE:     usize = 76;
pub const SYS_TEE:        usize = 77;
pub const SYS_COPY_FILE_RANGE: usize = 285;
pub const SYS_PREADV2:    usize = 286;
pub const SYS_PWRITEV2:   usize = 287;
pub const SYS_OPENAT:     usize = 56;
pub const SYS_CLOSE:      usize = 57;
pub const SYS_CLOSE_RANGE: usize = 436;
pub const SYS_STATFS:     usize = 43;
pub const SYS_FSTATFS:    usize = 44;
pub const SYS_FSTAT:      usize = 80;
pub const SYS_NEWFSTATAT: usize = 79;
pub const SYS_STATX:      usize = 291;
pub const SYS_FACCESSAT:  usize = 48;
pub const SYS_FACCESSAT2: usize = 439;
pub const SYS_LSEEK:      usize = 62;
pub const SYS_IOCTL:      usize = 29;
pub const SYS_PPOLL:      usize = 73;
pub const SYS_EPOLL_CREATE1: usize = 20;
pub const SYS_EPOLL_CTL:     usize = 21;
pub const SYS_EPOLL_PWAIT:   usize = 22;
pub const SYS_EPOLL_PWAIT2:  usize = 441;

// Process
pub const SYS_EXIT:       usize = 93;
pub const SYS_EXIT_GROUP: usize = 94;
pub const SYS_GETPID:     usize = 172;
pub const SYS_GETPPID:    usize = 173;
pub const SYS_GETUID:     usize = 174;
pub const SYS_GETEUID:    usize = 175;
pub const SYS_GETGID:     usize = 176;
pub const SYS_GETEGID:    usize = 177;
pub const SYS_CLONE:      usize = 220;
pub const SYS_EXECVE:     usize = 221;
pub const SYS_WAITID:     usize = 95;
pub const SYS_WAITPID:    usize = 260;
pub const SYS_SETPGID:    usize = 154;
pub const SYS_GETPGID:    usize = 155;
pub const SYS_GETSID:     usize = 156;
pub const SYS_SETSID:     usize = 157;
pub const SYS_SETPRIORITY: usize = 140;
pub const SYS_GETPRIORITY: usize = 141;
// Note: asm-generic (riscv64/loongarch64) has **no** `nice` syscall — glibc's
// `nice()` is implemented on top of `setpriority(PRIO_PROCESS, 0, ...)`, so
// 34 stays `mkdirat` and only `setpriority`/`getpriority` need implementing.
pub const SYS_UMASK:      usize = 166;

// Memory
pub const SYS_BRK:        usize = 214;
pub const SYS_MMAP:       usize = 222;
pub const SYS_MUNMAP:     usize = 215;
pub const SYS_MREMAP:     usize = 216;
pub const SYS_MPROTECT:   usize = 226;

// File system
pub const SYS_CHDIR:      usize = 49;
pub const SYS_FCHDIR:     usize = 50;
pub const SYS_CHROOT:     usize = 51;
pub const SYS_GETCWD:     usize = 17;
pub const SYS_UNLINKAT:   usize = 35;
pub const SYS_MKNODAT:    usize = 33;
pub const SYS_MKDIRAT:    usize = 34;
pub const SYS_LINKAT:     usize = 37;
pub const SYS_RENAMEAT:   usize = 38;
pub const SYS_RENAMEAT2:  usize = 276;
pub const SYS_GETDENTS64: usize = 61;
pub const SYS_DUP:        usize = 23;
pub const SYS_DUP3:       usize = 24;
/// 阶段 7：`fcntl()` -- needed to set `FD_CLOEXEC` on a descriptor that was not
/// created with `O_CLOEXEC` (`fopen(..., "e")`, `posix_spawn()`, busybox shell
/// redirections).
pub const SYS_FCNTL:      usize = 25;

// Signal
pub const SYS_KILL:        usize = 129;
pub const SYS_TKILL:       usize = 130;
pub const SYS_TGKILL:      usize = 131;
pub const SYS_SIGACTION:   usize = 134;
pub const SYS_SIGPROCMASK: usize = 135;
pub const SYS_SIGRETURN:   usize = 139;
pub const SYS_RT_SIGACTION:   usize = 134;
pub const SYS_RT_SIGPROCMASK: usize = 135;
pub const SYS_RT_SIGRETURN:   usize = 139;
pub const SYS_RT_SIGPENDING:  usize = 136;
pub const SYS_SIGALTSTACK:    usize = 132;
/// 维度三：实时信号（排队语义）。
pub const SYS_RT_SIGSUSPEND:     usize = 133;
pub const SYS_RT_SIGTIMEDWAIT:   usize = 137;
pub const SYS_RT_SIGQUEUEINFO:   usize = 138;
pub const SYS_RT_TGSIGQUEUEINFO: usize = 240;

// ============================================================
// 维度一：凭证 / 维度六：隔离
// ============================================================
pub const SYS_SETREGID:   usize = 143;
pub const SYS_SETGID:     usize = 144;
pub const SYS_SETREUID:   usize = 145;
pub const SYS_SETUID:     usize = 146;
pub const SYS_SETRESUID:  usize = 147;
pub const SYS_GETRESUID:  usize = 148;
pub const SYS_SETRESGID:  usize = 149;
pub const SYS_GETRESGID:  usize = 150;
pub const SYS_SETFSUID:   usize = 151;
pub const SYS_SETFSGID:   usize = 152;
pub const SYS_GETGROUPS:  usize = 158;
pub const SYS_SETGROUPS:  usize = 159;
pub const SYS_CAPGET:     usize = 90;
pub const SYS_CAPSET:     usize = 91;
pub const SYS_UNSHARE:    usize = 97;
pub const SYS_SETNS:      usize = 268;
/// 维度五：ptrace（调试器 / strace 的底层）。
pub const SYS_PTRACE:     usize = 117;

// ============================================================
// 维度四：事件机制（poll / epoll / eventfd / timerfd / signalfd）
// ============================================================
pub const SYS_EVENTFD2:        usize = 19;
pub const SYS_PSELECT6:        usize = 72;
pub const SYS_SIGNALFD4:       usize = 74;
pub const SYS_TIMERFD_CREATE:  usize = 85;
pub const SYS_TIMERFD_SETTIME: usize = 86;
pub const SYS_TIMERFD_GETTIME: usize = 87;

// Time
pub const SYS_GETCPU: usize = 168;
pub const SYS_GETTIMEOFDAY: usize = 169;
pub const SYS_TIMES:       usize = 153;
pub const SYS_CLOCK_GETTIME: usize = 113;
pub const SYS_CLOCK_GETRES: usize = 114;
pub const SYS_CLOCK_NANOSLEEP: usize = 115;
pub const SYS_NANOSLEEP: usize = 101;
pub const SYS_GETITIMER: usize = 102;
pub const SYS_SETITIMER: usize = 103;
pub const SYS_GETRUSAGE: usize = 165;
pub const SYS_SYSLOG: usize = 116;
pub const SYS_SYSINFO: usize = 179;

// System V shared memory
pub const SYS_MSGGET: usize = 186;
pub const SYS_MSGCTL: usize = 187;
pub const SYS_MSGRCV: usize = 188;
pub const SYS_MSGSND: usize = 189;
pub const SYS_SEMGET: usize = 190;
pub const SYS_SEMCTL: usize = 191;
pub const SYS_SEMTIMEDOP: usize = 192;
pub const SYS_SEMOP: usize = 193;
pub const SYS_FADVISE64: usize = 223;
pub const SYS_SHMGET: usize = 194;
pub const SYS_SHMCTL: usize = 195;
pub const SYS_SHMAT:  usize = 196;
pub const SYS_SHMDT:  usize = 197;

// Network
pub const SYS_SOCKET:     usize = 198;
pub const SYS_BIND:        usize = 200;
pub const SYS_LISTEN:      usize = 201;
pub const SYS_ACCEPT:      usize = 202;
/// 阶段 7：`accept4()` -- `accept()` with `SOCK_CLOEXEC`/`SOCK_NONBLOCK`.
pub const SYS_ACCEPT4:     usize = 242;
pub const SYS_CONNECT:     usize = 203;
pub const SYS_SENDTO:      usize = 206;
pub const SYS_RECVFROM:    usize = 207;
/// `sendmsg(2)`. Note that 211/212 are *not* `send`/`recv`: those two do not
/// exist in the asm-generic ABI used by riscv64 and loongarch64, where libc's
/// `send()`/`recv()` are `sendto()`/`recvfrom()` with a `NULL` address.
pub const SYS_SENDMSG:     usize = 211;
/// `recvmsg(2)`; see [`SYS_SENDMSG`].
pub const SYS_RECVMSG:     usize = 212;
pub const SYS_SHUTDOWN:    usize = 210;
pub const SYS_GETSOCKNAME: usize = 204;
pub const SYS_GETPEERNAME: usize = 205;
pub const SYS_SETSOCKOPT:  usize = 208;
pub const SYS_GETSOCKOPT:  usize = 209;
pub const SYS_SOCKETPAIR:  usize = 199;

// Other
pub const SYS_GETTID:     usize = 178;
const CLONE_PARENT_SETTID: usize = 0x0010_0000;
const CLONE_CHILD_CLEARTID: usize = 0x0020_0000;
const CLONE_CHILD_SETTID: usize = 0x0100_0000;
const CLONE_NEWNS: usize = 0x0002_0000;
const CLONE_NEWIPC: usize = 0x0800_0000;
const CLONE_NEWUTS: usize = 0x0400_0000;
const SYS_SETHOSTNAME: usize = 161;
const SYS_SETDOMAINNAME: usize = 162;
pub const SYS_UNAME:      usize = 160;
pub const SYS_PIPE2:      usize = 59;
pub const SYS_MOUNT:      usize = 40;
pub const SYS_UMOUNT2:    usize = 39;
pub const SYS_SYMLINKAT:  usize = 36;
pub const SYS_READLINKAT: usize = 78;
pub const SYS_FCHMODAT:   usize = 53;
pub const SYS_FCHMOD:     usize = 52;
pub const SYS_FCHOWNAT:   usize = 54;
pub const SYS_FCHOWN:     usize = 55;
pub const SYS_FALLOCATE: usize = 47;
pub const SYS_TRUNCATE:   usize = 45;
pub const SYS_FTRUNCATE:  usize = 46;
pub const SYS_FSYNC:      usize = 82;
pub const SYS_FDATASYNC:  usize = 83;
pub const SYS_SYNCFS:     usize = 267;
pub const SYS_FLOCK:      usize = 32;
pub const SYS_YIELD:      usize = 124;
pub const SYS_SCHED_YIELD: usize = 124;
pub const SYS_SET_TID_ADDRESS: usize = 96;
pub const SYS_PRCTL:      usize = 167;
#[cfg(target_arch = "riscv64")]
pub const SYS_GETRLIMIT: usize = 163;
#[cfg(target_arch = "riscv64")]
pub const SYS_SETRLIMIT: usize = 164;
pub const SYS_PRLIMIT64:  usize = 261;
pub const SYS_RSEQ:       usize = 293;
pub const SYS_MEMBARRIER: usize = 283;
pub const SYS_MEMFD_CREATE: usize = 279;
pub const SYS_GETRANDOM:  usize = 278;
pub const SYS_SET_ROBUST_LIST: usize = 99;
pub const SYS_GET_ROBUST_LIST: usize = 100;
pub const SYS_FUTEX:      usize = 98;
pub const SYS_SCHED_SETAFFINITY: usize = 122;
pub const SYS_SCHED_GETAFFINITY: usize = 123;
pub const SYS_SCHED_SETPARAM: usize = 118;
pub const SYS_SCHED_SETSCHEDULER: usize = 119;
pub const SYS_SCHED_GETSCHEDULER: usize = 120;
pub const SYS_SCHED_GETPARAM: usize = 121;
pub const SYS_SCHED_GET_PRIORITY_MAX: usize = 125;
pub const SYS_SCHED_GET_PRIORITY_MIN: usize = 126;
pub const SYS_SCHED_RR_GET_INTERVAL: usize = 127;
pub const SYS_MINCORE:    usize = 232;
pub const SYS_MADVISE:    usize = 233;
pub const SYS_MSYNC:      usize = 227;
pub const SYS_MLOCK:      usize = 228;
pub const SYS_MUNLOCK:    usize = 229;
pub const SYS_MLOCKALL:   usize = 230;
pub const SYS_MUNLOCKALL: usize = 231;
pub const SYS_MLOCK2:     usize = 284;
#[cfg(target_arch = "riscv64")]
pub const SYS_RISCV_FLUSH_ICACHE: usize = 259;
pub const SYS_UTIMENSAT:  usize = 88;
pub const SYS_SYNC:       usize = 81;

// ============================================================
// Clone flags (from Linux)
// ============================================================
pub const CLONE_VM:       u64 = 0x100;
pub const CLONE_FS:       u64 = 0x200;
pub const CLONE_FILES:    u64 = 0x400;
pub const CLONE_SIGHAND:  u64 = 0x800;
pub const CLONE_PIDFD:    u64 = 0x1000;
pub const CLONE_PARENT:   u64 = 0x8000;
pub const CLONE_THREAD:   u64 = 0x10000;
pub const CLONE_SYSVSEM:  u64 = 0x40000;
pub const CLONE_VFORK:    u64 = 0x4000;

// ============================================================
// Syscall dispatcher
// ============================================================

/// Counts syscalls that fell through to the `ENOSYS` arm, so the warning can be
/// rate-limited (see [`syscall_dispatch`]).
static UNIMPLEMENTED_SYSCALLS: AtomicUsize = AtomicUsize::new(0);

/// Dispatch a system call.
///
/// # Arguments
/// * `sys_num` - The system call number (asm-generic numbering, shared by
///   riscv64 and loongarch64)
/// * `args` - Up to 6 arguments (from registers a0-a5)
///
/// # Return-value contract
/// The value becomes `a0` on return to user mode, and the rule glibc (and
/// therefore every test program) relies on is:
///
/// * `>= 0` -- success; the meaning is syscall-specific (byte count, fd,
///   address, 0 for "just ok");
/// * `-1 ..= -4095` -- failure, and `-ret` **is** the Linux errno. This is why
///   the `Err` arm maps through [`LinuxError::from`] instead of using
///   `AxError::code()`: the latter is ArceOS's internal `AxErrorKind` number
///   (`NoSuchProcess` is 25 there but `ENOTTY` in Linux, `PermissionDenied` is
///   5 but `EIO`...), and glibc would decode it into the wrong `errno`.
///
/// A successful pointer-returning call (`mmap`, `brk`) never lands in
/// `-1 ..= -4095` because user addresses are below [`crate::uaccess::USER_SPACE_END`]
/// (256 GiB), far away from the sign-extended `-errno` range.
pub fn syscall_dispatch(sys_num: usize, args: [usize; 6]) -> isize {
    axlog::info!("SYSCALL ENTER: sys_num={}, args=[{}, {}, {}, {}, {}, {}]", 
        sys_num, args[0], args[1], args[2], args[3], args[4], args[5]);

    // 阶段 0：观测当前执行流与系统调用号（含前几个参数，便于看 fork/execve/wait4）。
    crate::trace_log!(
        "syscall: pid{} nr={} args=[{:#x}, {:#x}, {:#x}, {:#x}, {:#x}, {:#x}]",
        current_pid(), sys_num,
        args[0], args[1], args[2], args[3], args[4], args[5]
    );

    let result = match sys_num {
        // Process management
        SYS_CLONE      => {
            // LoongArch Linux passes child_tid before tls in the legacy clone ABI.
            #[cfg(target_arch = "loongarch64")]
            let (tls, child_tid) = (args[4], args[3]);
            #[cfg(not(target_arch = "loongarch64"))]
            let (tls, child_tid) = (args[3], args[4]);
            sys_clone(args[0], args[1], args[2], tls, child_tid)
        }
        SYS_EXECVE     => sys_execve(args[0], args[1], args[2]),
        SYS_WAITPID    => sys_waitpid(args[0] as i32, args[1], args[2] as u32, args[3]),
        SYS_WAITID     => sys_waitid(args[0] as i32, args[1] as i32, args[2], args[3] as u32, args[4]),
        SYS_EXIT       => sys_exit(args[0] as i32),
        SYS_EXIT_GROUP => sys_exit_group(args[0] as i32),
        SYS_GETPID     => sys_getpid(),
        SYS_GETPPID    => sys_getppid(),
        SYS_GETUID | SYS_GETEUID | SYS_GETGID | SYS_GETEGID => sys_getuid_family(sys_num),
        // 维度一：凭证的写侧 + 维度六的"明确不支持"。
        SYS_SETUID     => sys_setuid(args[0]),
        SYS_SETREUID   => sys_setreuid(args[0], args[1]),
        SYS_SETRESUID  => sys_setresuid(args[0], args[1], args[2]),
        SYS_GETRESUID  => sys_getresuid(args[0], args[1], args[2]),
        SYS_SETGID     => sys_setgid(args[0]),
        SYS_SETREGID   => sys_setregid(args[0], args[1]),
        SYS_SETRESGID  => sys_setresgid(args[0], args[1], args[2]),
        SYS_GETRESGID  => sys_getresgid(args[0], args[1], args[2]),
        SYS_SETFSUID   => sys_setfsuid(args[0]),
        SYS_SETFSGID   => sys_setfsgid(args[0]),
        SYS_GETGROUPS  => sys_getgroups(args[0], args[1]),
        SYS_SETGROUPS  => sys_setgroups(args[0], args[1]),
        SYS_CAPGET     => sys_capget(args[0], args[1]),
        SYS_CAPSET     => sys_capset(args[0], args[1]),
        SYS_UNSHARE    => sys_unshare(args[0]),
        SYS_SETNS      => sys_setns(args[0], args[1]),
        SYS_SETPRIORITY => sys_setpriority(args[0], args[1], args[2] as isize),
        SYS_GETPRIORITY => sys_getpriority(args[0], args[1]),
        SYS_UMASK      => Ok(core::mem::replace(&mut current_pcb().lock().fs_context.lock().umask, args[0] & 0o777) as isize),
        // 阶段 8: process groups / sessions.
        SYS_SETPGID    => sys_setpgid(args[0], args[1]),
        SYS_GETPGID    => sys_getpgid(args[0]),
        SYS_GETSID     => sys_getsid(args[0]),
        SYS_SETSID     => sys_setsid(),

        // Memory
        SYS_BRK        => sys_brk(args[0]),
        SYS_MSGGET     => crate::sysv_msg::msgget(&crate::ipc::current(), args[0] as i32, args[1] as u32),
        SYS_MSGCTL     => crate::sysv_msg::msgctl(&crate::ipc::current(), args[0] as i32, args[1] as u32, args[2]),
        SYS_MSGRCV     => crate::sysv_msg::msgrcv(&crate::ipc::current(), args[0] as i32, args[1], args[2], args[3] as i64, args[4] as u32),
        SYS_MSGSND     => crate::sysv_msg::msgsnd(&crate::ipc::current(), args[0] as i32, args[1], args[2], args[3] as u32),
        SYS_SEMGET => crate::sysv_sem::semget(&crate::ipc::current(), args[0] as i32,args[1] as i32,args[2]),
        SYS_SEMCTL => crate::sysv_sem::semctl(&crate::ipc::current(), args[0] as i32,args[1] as i32,args[2],args[3]),
        SYS_SEMOP | SYS_SEMTIMEDOP => crate::sysv_sem::semop(&crate::ipc::current(), args[0] as i32,args[1],args[2],if sys_num == SYS_SEMTIMEDOP { args[3] } else { 0 }),
        SYS_FADVISE64  => sys_fadvise64(args[0], args[1] as i64, args[2] as i64, args[3] as u32),
        SYS_SHMGET     => crate::sysv_shm::shmget(&crate::ipc::current(), args[0] as i32, args[1], args[2]),
        SYS_SHMCTL     => crate::sysv_shm::shmctl(&crate::ipc::current(), args[0] as i32, args[1], args[2]),
        SYS_SHMAT      => crate::sysv_shm::shmat(&crate::ipc::current(), args[0] as i32, args[1], args[2]),
        SYS_SHMDT      => crate::sysv_shm::shmdt(args[0]),
        SYS_MMAP       => sys_mmap(args[0], args[1], args[2], args[3], args[4], args[5]),
        SYS_MUNMAP     => sys_munmap(args[0], args[1]),
        SYS_MREMAP     => sys_mremap(args[0], args[1], args[2], args[3], args[4]),
        SYS_MPROTECT   => sys_mprotect(args[0], args[1], args[2]),

        // I/O
        SYS_READ       => sys_read(args[0], args[1], args[2]),
        SYS_WRITE      => sys_write(args[0], args[1], args[2]),
        SYS_READV      => sys_readv(args[0], args[1], args[2]),
        SYS_WRITEV     => sys_writev(args[0], args[1], args[2]),
        SYS_PREAD64    => sys_pread64(args[0], args[1], args[2], args[3] as i64),
        SYS_PWRITE64   => sys_pwrite64(args[0], args[1], args[2], args[3] as i64),
        SYS_PREADV     => sys_preadv(args[0], args[1], args[2], args[3] as i64),
        SYS_PWRITEV    => sys_pwritev(args[0], args[1], args[2], args[3] as i64),
        // Native LP64 supplies the complete offset in a3. The raw Linux ABI
        // reserves a4 for the high word and passes RWF flags in a5.
        SYS_SENDFILE    => sys_sendfile(args[0], args[1], args[2], args[3]),
        SYS_VMSPLICE    => splice::user_vectors(args[0], args[1], args[2], args[3] as u32),
        SYS_SPLICE      => splice::transfer(args[0], args[1], args[2], args[3], args[4], args[5] as u32),
        SYS_TEE         => splice::duplicate(args[0], args[1], args[2], args[3] as u32),
        SYS_COPY_FILE_RANGE => sys_copy_file_range(args[0], args[1], args[2], args[3], args[4], args[5] as u32),
        SYS_PREADV2    => sys_preadv2(args[0], args[1], args[2], args[3] as i64, args[5] as u32),
        SYS_PWRITEV2   => sys_pwritev2(args[0], args[1], args[2], args[3] as i64, args[5] as u32),
        SYS_OPENAT     => sys_openat(args[0], args[1], args[2], args[3]),
        SYS_CLOSE      => sys_close(args[0]),
        SYS_CLOSE_RANGE => sys_close_range(args[0] as u32, args[1] as u32, args[2] as u32),
        SYS_DUP        => sys_dup(args[0]),
        SYS_DUP3       => sys_dup3(args[0], args[1], args[2]),
        SYS_FCNTL      => sys_fcntl(args[0], args[1], args[2]),
        SYS_LSEEK      => sys_lseek(args[0], args[1] as i64, args[2]),
        // The Linux ioctl command is an unsigned 32-bit argument on LP64.
        SYS_IOCTL      => sys_ioctl(args[0], args[1] as u32 as usize, args[2]),
        SYS_PPOLL => with_poll_sigmask(args[3], args[4], || sys_ppoll(args[0], args[1], args[2])),
        SYS_EPOLL_CREATE1 => sys_epoll_create1(args[0] as u32),
        SYS_EPOLL_CTL => sys_epoll_ctl(args[0] as i32, args[1] as i32, args[2] as i32, args[3]),
        SYS_EPOLL_PWAIT | SYS_EPOLL_PWAIT2 => sys_epoll_pwait(args, sys_num == SYS_EPOLL_PWAIT2),
        SYS_STATFS     => sys_statfs(args[0], args[1]),
        SYS_FSTATFS    => sys_fstatfs(args[0], args[1]),
        SYS_FSTAT      => sys_fstat(args[0], args[1]),
        SYS_NEWFSTATAT => sys_newfstatat(args[0], args[1], args[2], args[3]),
        SYS_STATX      => sys_statx(args[0], args[1], args[2], args[3], args[4]),
        SYS_FACCESSAT => sys_faccessat(args[0], args[1], args[2], 0),
        SYS_FACCESSAT2 => sys_faccessat(args[0], args[1], args[2], args[3]),
        SYS_GETDENTS64 => sys_getdents64(args[0], args[1], args[2]),

        // File system
        SYS_CHROOT     => sys_chroot(args[0]),
        SYS_CHDIR      => sys_chdir(args[0]),
        SYS_FCHDIR     => sys_fchdir(args[0]),
        SYS_GETCWD     => sys_getcwd(args[0], args[1]),
        SYS_MKNODAT    => sys_mknodat(args[0], args[1], args[2] as u32, args[3] as u32),
        SYS_MKDIRAT    => sys_mkdirat(args[0], args[1], args[2]),
        SYS_UNLINKAT   => sys_unlinkat(args[0], args[1], args[2]),
        SYS_LINKAT     => sys_linkat(args[0], args[1], args[2], args[3], args[4]),
        SYS_RENAMEAT   => sys_renameat(args[0], args[1], args[2], args[3], 0),
        SYS_RENAMEAT2  => sys_renameat(args[0], args[1], args[2], args[3], args[4] as u32),
        SYS_PIPE2      => sys_pipe2(args[0], args[1]),
        SYS_MOUNT      => sys_mount(args[0], args[1], args[2], args[3], args[4]),
        SYS_UMOUNT2    => sys_umount2(args[0], args[1]),
        SYS_SYMLINKAT  => sys_symlinkat(args[0], args[1], args[2]),
        SYS_READLINKAT => sys_readlinkat(args[0], args[1], args[2], args[3]),
        SYS_FCHMODAT   => sys_fchmodat(args[0], args[1], args[2], args[3]),
        SYS_FCHMOD     => sys_fchmod(args[0], args[1]),
        SYS_FCHOWNAT   => sys_fchownat(args[0], args[1], args[2], args[3], args[4]),
        SYS_FCHOWN     => sys_fchown(args[0], args[1], args[2]),
        SYS_TRUNCATE   => sys_truncate(args[0], args[1]),
        SYS_FALLOCATE  => sys_fallocate(args[0], args[1], args[2] as i64, args[3] as i64),
        SYS_FTRUNCATE  => sys_ftruncate(args[0], args[1]),
        SYS_FSYNC      => sys_fsync(args[0]),
        SYS_FDATASYNC  => sys_fdatasync(args[0]),
        SYS_SYNCFS     => sys_syncfs(args[0]),
        SYS_FLOCK      => sys_flock(args[0], args[1]),

        // Time
        SYS_GETCPU => sys_getcpu(args[0], args[1]),
        SYS_GETTIMEOFDAY => sys_gettimeofday(args[0], args[1]),
        SYS_TIMES      => sys_times(args[0]),
        SYS_CLOCK_GETTIME => sys_clock_gettime(args[0], args[1]),
        SYS_CLOCK_GETRES => sys_clock_getres(args[0], args[1]),
        SYS_NANOSLEEP => sys_nanosleep(args[0], args[1]),
        SYS_GETITIMER => sys_itimer(args[0], None, args[1]),
        SYS_SETITIMER => sys_itimer(args[0], Some(args[1]), args[2]),
        SYS_CLOCK_NANOSLEEP => sys_clock_nanosleep(args[0], args[1], args[2], args[3]),
        SYS_GETRUSAGE  => sys_getrusage(args[0], args[1]),
        SYS_SYSLOG     => sys_syslog(args[0] as i32, args[1], args[2] as i32),
        SYS_SYSINFO    => sys_sysinfo(args[0]),
        SYS_UTIMENSAT  => sys_utimensat(args[0], args[1], args[2], args[3]),

        // Signal
        SYS_KILL          => sys_kill(args[0], args[1]),
        SYS_TKILL         => sys_tkill(args[0], args[1]),
        SYS_TGKILL        => sys_tgkill(args[0], args[1], args[2]),
        SYS_SIGACTION | SYS_RT_SIGACTION => sys_sigaction(args[0], args[1], args[2], args[3]),
        SYS_SIGPROCMASK | SYS_RT_SIGPROCMASK => sys_sigprocmask(args[0], args[1], args[2]),
        SYS_SIGRETURN | SYS_RT_SIGRETURN => sys_sigreturn(),
        SYS_RT_SIGPENDING  => sys_sigpending(args[0]),
        SYS_SIGALTSTACK    => sys_sigaltstack(args[0], args[1]),
        // 维度三：实时信号队列（sigqueue 的载荷 + 同步等待）。
        SYS_RT_SIGQUEUEINFO   => sys_rt_sigqueueinfo(args[0] as i32, args[1], args[2]),
        SYS_RT_TGSIGQUEUEINFO => sys_rt_tgsigqueueinfo(args[0], args[1], args[2], args[3]),
        SYS_RT_SIGTIMEDWAIT   => sys_rt_sigtimedwait(args[0], args[1], args[2], args[3]),
        SYS_RT_SIGSUSPEND     => sys_sigsuspend(args[0], args[1]),
        // 维度五：ptrace。
        SYS_PTRACE            => sys_ptrace(args[0], args[1], args[2], args[3]),

        // 维度四：事件多路复用 + 事件对象。
        // 这是"进程能同时等一堆事件"的能力：没有它，进程只能串行等待，
        // 模型上就退化成批处理，而不是事件驱动。
        SYS_PSELECT6       => sys_select(args[0], args[1], args[2], args[3], args[4], args[5]),
        #[cfg(feature = "eventfd")]
        SYS_EVENTFD2       => sys_eventfd2(args[0] as u32, args[1] as u32),
        #[cfg(not(feature = "eventfd"))]
        SYS_EVENTFD2       => Err(linux_err(LinuxError::ENOSYS)),
        SYS_TIMERFD_CREATE => sys_timerfd_create(args[0], args[1]),
        SYS_TIMERFD_SETTIME => sys_timerfd_settime(args[0], args[1], args[2], args[3]),
        SYS_TIMERFD_GETTIME => sys_timerfd_gettime(args[0], args[1]),
        SYS_SIGNALFD4      => sys_signalfd4(args[0] as isize, args[1], args[2], args[3]),

        // Network
        SYS_SOCKET     => crate::net::sys_socket(args[0], args[1], args[2]),
        SYS_BIND        => crate::net::sys_bind(args[0], args[1], args[2]),
        SYS_LISTEN      => crate::net::sys_listen(args[0], args[1]),
        SYS_ACCEPT      => crate::net::sys_accept(args[0], args[1], args[2]),
        SYS_ACCEPT4     => crate::net::sys_accept4(args[0], args[1], args[2], args[3]),
        SYS_CONNECT     => crate::net::sys_connect(args[0], args[1], args[2]),
        SYS_SENDTO      => crate::net::sys_sendto(args[0], args[1], args[2], args[3], args[4], args[5]),
        SYS_RECVFROM    => crate::net::sys_recvfrom(args[0], args[1], args[2], args[3], args[4], args[5]),
        SYS_SENDMSG     => crate::net::sys_sendmsg(args[0], args[1], args[2]),
        SYS_RECVMSG     => crate::net::sys_recvmsg(args[0], args[1], args[2]),
        SYS_SHUTDOWN    => crate::net::sys_shutdown(args[0], args[1]),
        SYS_GETSOCKNAME => crate::net::sys_getsockname(args[0], args[1], args[2]),
        SYS_GETPEERNAME => crate::net::sys_getpeername(args[0], args[1], args[2]),
        SYS_SETSOCKOPT  => crate::net::sys_setsockopt(args[0], args[1], args[2], args[3], args[4]),
        SYS_GETSOCKOPT  => crate::net::sys_getsockopt(args[0], args[1], args[2], args[3], args[4]),

        // Scheduling
        SYS_YIELD | SYS_SCHED_YIELD => sys_yield(),

        // Other
        SYS_GETTID     => sys_gettid(),
        SYS_UNAME      => sys_uname(args[0]),
        SYS_SETHOSTNAME | SYS_SETDOMAINNAME => sys_set_uts_name(args[0], args[1], sys_num == SYS_SETDOMAINNAME),
        SYS_SET_TID_ADDRESS => sys_set_tid_address(args[0]),
        SYS_PRCTL      => sys_prctl(args[0], args[1], args[2], args[3]),
        #[cfg(target_arch = "riscv64")]
        SYS_GETRLIMIT | SYS_SETRLIMIT if args[1] == 0 => Err(AxError::BadAddress),
        #[cfg(target_arch = "riscv64")]
        SYS_GETRLIMIT  => sys_prlimit64(0, args[0], 0, args[1]),
        #[cfg(target_arch = "riscv64")]
        SYS_SETRLIMIT  => sys_prlimit64(0, args[0], args[1], 0),
        SYS_PRLIMIT64  => sys_prlimit64(args[0], args[1], args[2], args[3]),
        SYS_RSEQ       => Err(AxError::Unsupported),
        SYS_MEMBARRIER => memory_order::membarrier(args[0] as i32, args[1] as u32),
        SYS_MLOCK => sys_lock_memory(args[0], args[1], 0, true),
        SYS_MLOCK2 => sys_lock_memory(args[0], args[1], args[2], true),
        SYS_MUNLOCK => sys_lock_memory(args[0], args[1], 0, false),
        SYS_MLOCKALL => sys_mlockall(args[0] as u32),
        SYS_MUNLOCKALL => sys_munlockall(),
        SYS_SET_ROBUST_LIST => sys_set_robust_list(args[0], args[1]),
        SYS_GET_ROBUST_LIST => sys_get_robust_list(args[0] as i32, args[1], args[2]),
        SYS_FUTEX      => sys_futex(args[0], args[1], args[2], args[3]),
        SYS_SCHED_SETAFFINITY => sys_setaffinity(args[0], args[1], args[2]),
        SYS_SCHED_GETAFFINITY => sys_getaffinity(args[0], args[1], args[2]),
        SYS_SCHED_SETSCHEDULER => sys_setscheduler(args[0], args[1], args[2]),
        SYS_SCHED_GETSCHEDULER => sys_getscheduler(args[0]),
        SYS_SCHED_SETPARAM => sys_setparam(args[0], args[1]),
        SYS_SCHED_GETPARAM => sys_getparam(args[0], args[1]),
        SYS_SCHED_GET_PRIORITY_MAX => sys_get_priority_max(args[0]),
        SYS_SCHED_GET_PRIORITY_MIN => sys_get_priority_min(args[0]),
        SYS_SCHED_RR_GET_INTERVAL => sys_sched_rr_get_interval(args[0], args[1]),
        SYS_MINCORE   => sys_mincore(args[0], args[1], args[2]),
        SYS_MADVISE   => sys_madvise(args[0], args[1], args[2]),
        SYS_MSYNC => sys_msync(args[0], args[1], args[2]),
        SYS_SYNC => {
            memfs::sync_mounts();
            Ok(0)
        }
        #[cfg(target_arch = "riscv64")]
        SYS_RISCV_FLUSH_ICACHE => memory_order::riscv_flush_icache(args[2]),
        SYS_MEMFD_CREATE => sys_memfd_create(args[0], args[1] as u32),
        SYS_GETRANDOM  => sys_getrandom(args[0], args[1]),
        SYS_SOCKETPAIR => crate::net::sys_socketpair(args[0], args[1], args[2], args[3]),

        _ => {
            // An unimplemented number is a *contract*, not a crash: glibc probes
            // optional syscalls (`clone3`, `statx`, `rseq`, ...) and falls back
            // on `ENOSYS`, so the answer must be exactly that. The warning is
            // rate-limited because a probe inside a loop would otherwise flood
            // the serial console and slow the run down to a crawl.
            let seen = UNIMPLEMENTED_SYSCALLS.fetch_add(1, Ordering::Relaxed);
            if seen < 32 {
                axlog::warn!("Unimplemented syscall: {} (args: {:?})", sys_num, args);
            } else if seen % 256 == 0 {
                axlog::warn!(
                    "Unimplemented syscall: {} ({} such calls so far)",
                    sys_num,
                    seen + 1
                );
            } else {
                axlog::debug!("Unimplemented syscall: {} (args: {:?})", sys_num, args);
            }
            Err(AxError::Unsupported)
        }
    };

    match result {
        Ok(val) => {
            // Guard the success path: glibc reads any return value in
            // `-4095 ..= -1` as `-errno`, so such a value must never escape a
            // successful syscall. User addresses are all below
            // `USER_SPACE_END`, so this can only fire on a kernel bug -- it is
            // reported instead of silently corrupting the caller's `errno`.
            if (-4095isize..0).contains(&val) {
                axlog::warn!(
                    "syscall {} returned {} from its success path; user space would read that as errno {}",
                    sys_num, val, -val
                );
            }
            axlog::info!("SYSCALL EXIT: sys_num={}, result=Ok({})", sys_num, val);
            val as isize
        }
        Err(e) => {
            axlog::debug!("SYSCALL EXIT: sys_num={}, result=Err({:?})", sys_num, e);
            // 阶段 8 修正：`AxError::code()` 返回的是 ArceOS **内部**的
            // `AxErrorKind` 判别值（1..=25），不是 Linux errno —— 例如
            // `NoSuchProcess` 会变成 25(ENOTTY)、`PermissionDenied` 变成 5。
            // 用户态 glibc 直接把返回值取负当 errno 用，所以这里必须先映射成
            // 真正的 Linux errno 再返回（见 `LinuxError::from`）。
            -(LinuxError::from(e).code() as isize)
        }
    }
}

/// 返回一个**精确指定** Linux errno 的错误。
///
/// 通用的 `AxErrorKind` 覆盖不了所有情况（比如 `ECHILD`、`EPERM` 没有对应
/// 的 kind），而这些错误号是用户态库真正检查的东西，所以显式构造。
/// 实现集中在 [`crate::uaccess::linux_errcode`]，`syscall.rs` 内保留这个名字
/// 只是为了让 200 多处调用点读起来更短。
#[inline]
fn linux_err(e: LinuxError) -> AxError {
    crate::uaccess::linux_errcode(e)
}

/// Legacy entry point kept for callers that only have three arguments
/// (`a0`-`a2`); the trap handlers use [`syscall_dispatch`] with all six.
///
/// This used to be *the* entry point, so a few external test harnesses may still
/// call it. It must not be confused with `syscall_dispatch`: arguments 4-6 are
/// zeroed here, which is fine only for the syscalls that take at most three.
pub fn syscall(sys_num: usize, args: [usize; 3]) -> isize {
    syscall_dispatch(sys_num, [args[0], args[1], args[2], 0, 0, 0])
}

// ============================================================
// Helper: get current process PCB
// ============================================================

/// Get the PCB of the current process.
fn current_pcb() -> Arc<axstd::sync::Mutex<ProcessControlBlock>> {
    let pid = current_pid();
    process::process_manager().lock().get(pid)
        .expect("Current process not found in process manager")
}

/// Get the PID of the current task (its own TID).
///
/// 阶段 5：PCB 是按线程分配的，`pid == tid`。进程级的标识（`getpid()` 的返回
/// 值）请用 [`current_tgid`]。
fn current_pid() -> Pid {
    let task = axtask::current();
    axtask::TaskExtRef::<crate::TaskExtImpl>::task_ext(&*task).pid
}

/// Get the TGID (thread-group ID) of the current task.
///
/// This is what `getpid()` reports: the PID of the process, i.e. of the thread
/// group's leader.
fn current_tgid() -> Pid {
    crate::task::current_tgid()
}

// ============================================================
// Process syscalls
// ============================================================

/// sys_fork: Create a child process by duplicating the current process.
///
/// The child gets a copy of the parent's address space (COW),
/// file descriptor table, and other resources.
/// Returns 0 to the child, child's PID to the parent.
fn sys_fork() -> AxResult<isize> {
    sys_fork_with_stack(0, crate::task::SIGCHLD, 0, 0, 0, None, None)
}

fn copy_user_pages(
    src: &axmm::AddrSpace,
    dst: &mut axmm::AddrSpace,
    start: usize,
    end: usize,
) -> AxResult<()> {
    const PAGE: usize = 4096;
    let start = start & !(PAGE - 1);
    let mut va = start;
    while va < end {
        if let Ok((_, flags, _)) = src.query(VirtAddr::from_usize(va)) {
            // Preserve the parent's permission bits exactly.  In particular,
            // the trap-context page is deliberately mapped without USER so
            // that S-mode can access it; forcing USER here makes __alltraps
            // fault on every store (sstatus.SUM is 0).
            dst.map_alloc(VirtAddr::from_usize(va), PAGE, flags, true)?;
            let mut page = [0u8; PAGE];
            src.read(VirtAddr::from_usize(va), &mut page)?;
            dst.write(VirtAddr::from_usize(va), &page)?;
        }
        va += PAGE;
    }
    Ok(())
}

fn child_trap_context(stack: usize, tls: Option<usize>) -> TrapContext {
    // The saved frame contains only register values and owns no resources.
    let mut context = unsafe { core::ptr::read(crate::task::current_trap_cx_cached()) };
    context.x[10] = 0; // fork and clone return zero in the child.
    if stack != 0 {
        context.set_sp(stack);
    }
    if let Some(tls) = tls {
        context.x[4] = tls; // Both trap implementations save the thread pointer here.
    }
    context
}

fn sys_fork_with_stack(
    stack: usize,
    parent_signal: usize,
    flags: usize,
    ptid: usize,
    ctid: usize,
    tls: Option<usize>,
    vfork: Option<Arc<process::VforkCompletion>>,
) -> AxResult<isize> {
    // 阶段 5：孩子属于"进程"，所以子进程的 `ppid` 是父进程的 TGID（从 worker
    // 线程 fork 出来的孩子，父进程仍然是整个线程组）。资源仍然从调用者自己的
    // PCB 上读：同一线程组的 PCB 共享同一批 `Arc`。
    let share_fs = flags & CLONE_FS as usize != 0;
    let parent_pid = current_tgid();
    // wait4 takes the process table before inspecting child PCBs.
    let child_pid = process::process_manager().lock().alloc_pid();
    let parent_pcb = current_pcb();
    let mut parent = parent_pcb.lock();
    let parent_ipc = parent.ipc.clone();
    let child_undo = if flags & CLONE_SYSVSEM as usize != 0 {
        Some(parent.sem_undo.get_or_insert_with(|| Arc::new(crate::sysv_sem::UndoOwner::new(parent_ipc.clone()))).clone())
    } else { None };

    // 阶段 8: a forked child stays in the parent's process group and session.
    let (parent_pgid, parent_sid) = {
        let group = parent.thread_group.lock();
        (group.pgid, group.sid)
    };

    // Snapshot the parent's user mappings into an independent address space.
    let mut child_aspace = axmm::new_user_aspace(
        layout::user_space_base(),
        layout::user_space_size(),
    )?;
    crate::trap::map_trampoline_to_user(&mut child_aspace);
    let trap_ctx_vaddr = layout::trap_context_base();
    let child_space = Arc::new(axstd::sync::Mutex::new(child_aspace));
    let child_attachments = {
        let attachments = parent.shm_attachments.lock();
        let mut parent_aspace = parent.aspace.lock();
        let mut child_aspace = child_space.lock();
        child_aspace.register_membarrier(parent_aspace.membarrier_registrations());
        crate::trace_log!(
            "fork: pid={} brk={:#x} mmap_top={:#x}",
            parent_pid, parent.brk.as_usize(), parent.mmap_top.as_usize(),
        );
        // Fork traverses mapped areas between the kernel's reserved ranges.
        let mut start = layout::user_space_base();
        for reserved in layout::reserved_memory() {
            child_aspace.fork_cow_range(&mut parent_aspace, start, reserved.start)?;
            start = reserved.end;
        }
        // The trap-context page and the sigreturn trampoline stay private and
        // are copied eagerly: they are written by the kernel through the direct
        // map (which bypasses PTE permissions), and the child's trap context has
        // to hold *its* fork() return value (a0 = 0).
        copy_user_pages(
            &parent_aspace,
            &mut child_aspace,
            layout::sigtrampoline().as_usize(),
            layout::trap_context_base().as_usize() + 4096,
        )?;
        crate::shared_file_maps::inherit(&parent.aspace, &child_space);
        attachments.fork(child_pid as i32)
    };

    let trap_context = child_trap_context(stack, tls);
    let trap_context_bytes = unsafe {
        core::slice::from_raw_parts(
            &trap_context as *const TrapContext as *const u8,
            core::mem::size_of::<TrapContext>(),
        )
    };
    child_space.lock().write(trap_ctx_vaddr, trap_context_bytes)?;

    let page_table_root = child_space.lock().page_table_root().as_usize() as u64;

    // clone without CLONE_VM has two distinct destinations. NPTL uses the
    // child's TLS word to record robust mutex ownership after fork.
    if flags & CLONE_CHILD_SETTID != 0 && ctid != 0 {
        write_tid(&mut child_space.lock(), ctid, child_pid as u32)?;
    }
    if flags & CLONE_PARENT_SETTID != 0 && ptid != 0 {
        write_tid(&mut parent.aspace.lock(), ptid, child_pid as u32)?;
    }

    // Create child PCB
    let child_pcb = Arc::new(axstd::sync::Mutex::new(ProcessControlBlock {
        pid: child_pid,
        // A forked child is a brand-new process: it leads its own thread group.
        tgid: child_pid,
        ppid: parent_pid,
        state: ProcessState::Ready,
        exit_code: 0,
        exit_signal: 0,
        aspace: child_space,
        ipc: if flags & CLONE_NEWIPC != 0 { Arc::default() } else { parent_ipc },
        sem_undo: child_undo,
        shm_attachments: Arc::new(axstd::sync::Mutex::new(child_attachments)),
        user_stack_base: parent.user_stack_base,
        user_stack_size: parent.user_stack_size,
        heap_base: parent.heap_base,
        brk: parent.brk,
        mmap_top: parent.mmap_top,
        clear_child_tid: if flags & CLONE_CHILD_CLEARTID != 0 { ctid } else { 0 },
        robust_list_head: 0,
        fd_table: parent.clone_files(flags & CLONE_FILES as usize != 0),
        fs_context: if share_fs { parent.fs_context.clone() } else { Arc::new(Mutex::new(parent.fs_context.lock().clone())) },
        exe_path: Arc::new(axstd::sync::Mutex::new(parent.exe_path.lock().clone())),
        exe_backing: parent.exe_backing.clone(),
        argv: Arc::new(axstd::sync::Mutex::new(parent.argv.lock().clone())),
        children: Arc::new(axstd::sync::Mutex::new(Vec::new())),
        thread_group: Arc::new(axstd::sync::Mutex::new(process::ThreadGroup::new_child(
            child_pid, parent_pgid, parent_sid, parent_signal, parent.pid,
        ))),
        page_table_root: Arc::new(axstd::sync::Mutex::new(page_table_root)),
        signal_actions: Arc::new(axstd::sync::Mutex::new(*parent.signal_actions.lock())),
        signal_mask: Arc::new(axstd::sync::Mutex::new(parent.signal_mask.lock().clone())),
        pending_signals: Arc::new(axstd::sync::Mutex::new(Default::default())),
        suspend_saved_mask: None,
        sig_stack: Arc::new(axstd::sync::Mutex::new(*parent.sig_stack.lock())),
        wait_queue: Arc::new(axtask::WaitQueue::new()),
        vfork_completion: vfork.clone(),
        capture_output: false,
        output_buf: Arc::new(axstd::sync::Mutex::new(alloc::vec::Vec::new())),
        model: parent.model.fork_copy(false, flags & CLONE_NEWUTS != 0),
    }));

    // Register the child on the **leader**'s children list: children belong to
    // the process, not to the thread that happened to call fork(). The parent
    // guard is dropped first, `register_child_of_leader` re-locks the leader's
    // PCB (which may be this very PCB).
    drop(parent);
    process::register_child_of_leader(parent_pid, child_pid);

    // Register child with process manager
    process::process_manager().lock().add(child_pcb.clone());

    // Create a kernel thread for the child process.
    // The child task will enter user space via the trap_return mechanism,
    // which restores the trap context we just set up.
    let child_pid_for_closure = child_pid;
    let mut child_task = axtask::TaskInner::new(
        move || {
            // The child process starts here in kernel mode.
            // trap_return() will restore the trap context from the child's
            // address space and sret/ertn to user mode, where fork() returns 0.
            //
            // `trap_return()` only depends on the per-thread trap context page
            // and the architecture's own return path (`sret` on RISC-V,
            // `ertn` on LoongArch64), so both arches share this entry.
            #[cfg(has_user_trap)]
            crate::trap::trap_return();

            #[cfg(not(has_user_trap))]
            {
                axlog::error!("fork: trap_return not implemented for this arch");
                axtask::exit(1);
            }
        },
        alloc::format!("proc-{}", child_pid_for_closure),
        axconfig::TASK_STACK_SIZE,
    );

    // Initialize task extension with the child's PID. The child's trap context
    // page lives at `trap_ctx_vaddr` (written above), so record it on the task.
    let mut child_ext = crate::TaskExtImpl::new(child_pid, true);
    child_ext.trap_ctx_vaddr = trap_ctx_vaddr;
    child_task.init_task_ext(child_ext);

    // Spawn the child task
    process::spawn_user_task(child_task, &child_pcb);
    if let Some(vfork) = vfork { vfork.wait(); }

    // 阶段 0：观测 fork 结果
    crate::trace_log!("fork: parent={} child={} stack={:#x}", parent_pid, child_pid, stack);

    // Return child PID to parent
    Ok(child_pid as isize)
}

/// sys_clone: Create a new thread or process.
///
/// This is the Linux clone() system call.
///
/// * `CLONE_THREAD` -- 阶段 5：the child becomes a **thread** of the caller's
///   thread group. It shares the group's resources (`aspace`, `fd_table`,
///   `cwd`, `signal_actions`, the leader's wait queue) and gets the caller's
///   `tgid`, while its own `pid` is a freshly allocated TID.
/// * `CLONE_VM` without `CLONE_THREAD` -- a separate process that happens to
///   share the address space (its own thread group, like Linux).
/// * `CLONE_FILES` (阶段 7) -- share the fd table. Without it the child gets a
///   *copy* of the table, referring to the same files/pipes/sockets: `close()`
///   or `execve()` in one process then cannot disturb the other's descriptors.
/// * neither -- behaves like `fork()`.
///
/// Tid words (阶段 6), see [`process::ProcessControlBlock::clear_child_tid`]:
/// * `CLONE_PARENT_SETTID` -- store the new TID through `ptid` in the parent.
/// * `CLONE_CHILD_SETTID` -- store it through `ctid`, which lives in the shared
///   address space, so the write is visible to both sides immediately.
/// * `CLONE_CHILD_CLEARTID` -- remember `ctid` so that the child's exit hook
///   stores `0` there and wakes the futex, which is what `pthread_join()` waits
///   for (see [`crate::task::clear_child_tid`]).
fn sys_clone(
    flags: usize,
    stack: usize,
    ptid: usize,
    tls: usize,
    ctid: usize,
) -> AxResult<isize> {
    const CLONE_SETTLS: usize = 0x0008_0000;

    // 维度三：`RLIMIT_NPROC` 真正生效 —— 没有它，`fork()` 可以无限灌满内存，
    // "进程作为资源容器"就失去了上限。`EAGAIN` 是 Linux 的约定返回值。
    {
        let limit = {
            let pcb = current_pcb();
            let guard = pcb.lock();
            guard
                .model
                .rlimits.lock()
                .get(crate::cred::RLIMIT_NPROC)
                .map(|l| l.cur)
                .unwrap_or(u64::MAX)
        };
        let nproc = process::process_manager().lock().count() as u64;
        if limit != crate::cred::RLIM_INFINITY && nproc >= limit {
            axlog::warn!("fork: RLIMIT_NPROC={} reached ({} processes)", limit, nproc);
            return Err(linux_err(LinuxError::EAGAIN));
        }
    }

    // Flags this implementation cannot honour must be rejected instead of being
    // silently dropped: `CLONE_PIDFD` promises a pidfd in the user buffer, and a
    // caller that believes it got one would `close()`/`poll()` garbage.
    if flags & CLONE_NEWIPC != 0 && flags & CLONE_SYSVSEM as usize != 0
        || flags & CLONE_NEWNS != 0 && flags & CLONE_FS as usize != 0 {
        return Err(AxError::InvalidInput);
    }
    if flags & (CLONE_NEWIPC | CLONE_NEWUTS | CLONE_NEWNS) != 0 && !current_pcb().lock().model.cred.is_root() {
        return Err(linux_err(LinuxError::EPERM));
    }
    if flags & CLONE_NEWNS != 0 { return Err(AxError::InvalidInput); }
    if flags & CLONE_PIDFD as usize != 0 {
        return Err(linux_err(LinuxError::EINVAL));
    }

    let is_thread = flags & CLONE_THREAD as usize != 0;
    let share_signals = flags & CLONE_SIGHAND as usize != 0;
    if flags & 0xff > 64 || (is_thread && !share_signals)
        || (share_signals && flags & CLONE_VM as usize == 0) {
        return Err(AxError::InvalidInput);
    }
    let vfork = (flags & CLONE_VFORK as usize != 0).then(|| Arc::new(process::VforkCompletion::new()));
    let tls = (flags & CLONE_SETTLS != 0).then_some(tls);
    if !is_thread && flags & CLONE_VM as usize == 0 {
        return sys_fork_with_stack(stack, flags & 0xff, flags, ptid, ctid, tls, vfork);
    }

    // Thread-like clone: share the address space, fd table and cwd.
    // Reserve the PID before locking the PCB, as in fork.
    let child_pid = process::process_manager().lock().alloc_pid();
    let parent_pcb = current_pcb();
    let mut parent = parent_pcb.lock();
    let parent_ipc = parent.ipc.clone();
    let child_undo = if flags & CLONE_SYSVSEM as usize != 0 {
        Some(parent.sem_undo.get_or_insert_with(|| Arc::new(crate::sysv_sem::UndoOwner::new(parent_ipc.clone()))).clone())
    } else { None };

    // 阶段 5：线程加入调用者的线程组；`CLONE_VM` 但没带 `CLONE_THREAD` 的进程
    // 虽然共享地址空间，仍然自己当 leader。
    let (tgid, thread_group) = if is_thread {
        (parent.tgid, parent.thread_group.clone())
    } else {
        // 阶段 8: a `CLONE_VM`-without-`CLONE_THREAD` child is a process of its
        // own, but it still belongs to the caller's process group and session.
        let (pgid, sid) = {
            let group = parent.thread_group.lock();
            (group.pgid, group.sid)
        };
        (
            child_pid,
            Arc::new(axstd::sync::Mutex::new(process::ThreadGroup::new_child(
                child_pid, pgid, sid, flags & 0xff, parent.pid,
            ))),
        )
    };

    let shared_aspace = parent.aspace.clone();
    let mut aspace = shared_aspace.lock();

    // Each thread needs its own trap-context page inside the shared space.
    // Trap assembly accesses this page in supervisor mode with SUM clear.
    let range = layout::thread_trap_range();
    let tc_addr = aspace.find_free_area(range.start, PAGE_SIZE_4K, range)
        .ok_or_else(|| linux_err(LinuxError::EAGAIN))?;
    aspace.map_alloc(
        tc_addr,
        4096,
        axhal::paging::MappingFlags::READ | axhal::paging::MappingFlags::WRITE,
        true,
    )?;

    let trap_context = child_trap_context(stack, tls);
    let trap_context_bytes = unsafe {
        core::slice::from_raw_parts(
            &trap_context as *const TrapContext as *const u8,
            core::mem::size_of::<TrapContext>(),
        )
    };
    let setup = (|| -> AxResult {
        aspace.write(tc_addr, trap_context_bytes)?;

        if flags & CLONE_PARENT_SETTID != 0 && ptid != 0 {
            write_tid(&mut aspace, ptid, child_pid as u32)?;
        }
        // A clear-only address may already hold a userspace synchronization word.
        // Linux writes it only when the child exits unless CHILD_SETTID is set.
        if flags & CLONE_CHILD_SETTID != 0 && ctid != 0 {
            write_tid(&mut aspace, ctid, child_pid as u32)?;
        }
        Ok(())
    })();
    if let Err(err) = setup {
        let _ = aspace.unmap(tc_addr, PAGE_SIZE_4K);
        return Err(err);
    }
    drop(aspace);

    let child_pcb = Arc::new(axstd::sync::Mutex::new(ProcessControlBlock {
        pid: child_pid,
        tgid,
        // 阶段 5：线程与它的进程同父；`CLONE_VM` 但没带 `CLONE_THREAD` 的新进程
        // 的父进程是调用者所在的进程（TGID），并且要登记到 leader 的孩子表里。
        ppid: if is_thread { parent.ppid } else { parent.tgid },
        state: ProcessState::Ready,
        exit_code: 0,
        exit_signal: 0,
        aspace: shared_aspace,
        ipc: if flags & CLONE_NEWIPC != 0 { Arc::default() } else { parent_ipc },
        sem_undo: child_undo,
        shm_attachments: parent.shm_attachments.clone(),
        user_stack_base: parent.user_stack_base,
        user_stack_size: parent.user_stack_size,
        heap_base: parent.heap_base,
        brk: parent.brk,
        mmap_top: parent.mmap_top,
        // 阶段 6：`CLONE_CHILD_CLEARTID` 让内核记住"线程退出时要清零的地址"，
        // 这就是 `pthread_join()` 睡觉的那个 tid 字；`CLONE_CHILD_SETTID` 只是
        // 现在把 TID 写进去（上面已经写过）。两个标志都没带 -> 退出时无事可做。
        clear_child_tid: if flags & CLONE_CHILD_CLEARTID != 0 { ctid } else { 0 },
        // A new task has no registration even when it shares the address space.
        robust_list_head: 0,
        // 阶段 7：只有 `CLONE_FILES` 才共享 fd 表。共享地址空间但不带
        // `CLONE_FILES` 的 clone 也必须有自己的一份**拷贝**：
        // 否则子进程 `close()` 一个 socket 会把父进程的同一个描述符一起关掉，
        // 子进程 `execve()` 的 CLOEXEC 也会清掉父进程表里的描述符。
        fd_table: parent.clone_files(flags & CLONE_FILES as usize != 0),
        fs_context: if flags & CLONE_FS as usize != 0 { parent.fs_context.clone() } else { Arc::new(Mutex::new(parent.fs_context.lock().clone())) },
        exe_path: parent.exe_path.clone(),
        exe_backing: parent.exe_backing.clone(),
        argv: parent.argv.clone(),
        children: Arc::new(axstd::sync::Mutex::new(Vec::new())),
        thread_group: thread_group.clone(),
        page_table_root: parent.page_table_root.clone(),
        // 阶段 5：信号处理表（`signal_actions`）在线程组内是共享的（Linux 的
        // `CLONE_SIGHAND` 语义），信号屏蔽字、待处理信号和信号栈仍然是每个线程
        // 自己的。
        signal_actions: if share_signals {
            Arc::clone(&parent.signal_actions)
        } else {
            Arc::new(Mutex::new(*parent.signal_actions.lock()))
        },
        signal_mask: Arc::new(axstd::sync::Mutex::new(parent.signal_mask.lock().clone())),
        pending_signals: Arc::new(axstd::sync::Mutex::new(Default::default())),
        suspend_saved_mask: None,
        sig_stack: Arc::new(axstd::sync::Mutex::new(process::SigStackInfo::default())),
        // 线程共享 leader 的等待队列：`mark_exited` 唤醒的是父进程（TGID）挂在
        // leader PCB 上的那个队列，组里任何一个线程在 `wait4()` 里睡觉都要能被
        // 同一次 `notify_all()` 叫醒。
        vfork_completion: vfork.clone(),
        wait_queue: if is_thread {
            parent.wait_queue.clone()
        } else {
            Arc::new(axtask::WaitQueue::new())
        },
        capture_output: parent.capture_output,
        output_buf: parent.output_buf.clone(),
        model: {
            let mut model = parent.model.fork_copy(is_thread, flags & CLONE_NEWUTS != 0);
            #[cfg(target_arch = "riscv64")]
            { model.dumpable = parent.model.dumpable.clone(); }
            model
        },
    }));
    let parent_tgid = parent.tgid;
    drop(parent);
    process::process_manager().lock().add(child_pcb.clone());
    if is_thread {
        // 登记进线程组：`wait4()` 要等它退出才报告 leader 的退出状态，
        // `exit_group()` 也要能找到它。
        thread_group.lock().add_thread(child_pid);
    } else {
        // A `CLONE_VM`-only child is a process of its own: it is a child of the
        // caller's thread group, so `wait4()` can collect it.
        process::register_child_of_leader(parent_tgid, child_pid);
    }

    let pid_for_task = child_pid;
    let mut task = axtask::TaskInner::new(
        move || {
            {
                let cx = crate::task::current_trap_cx();
                crate::trace_log!(
                    "thread {} entered: sepc={:#x} sp={:#x} sstatus={:?}",
                    pid_for_task, cx.sepc, cx.x[2], cx.sstatus
                );
            }
            #[cfg(has_user_trap)]
            crate::trap::trap_return();
            #[cfg(not(has_user_trap))]
            axtask::exit(1);
        },
        alloc::format!("thread-{}", pid_for_task),
        axconfig::TASK_STACK_SIZE,
    );
    // Threads share the address space but not the trap-context page: point the
    // new task at the page `clone` just allocated for it.
    let mut ext = crate::TaskExtImpl::new(child_pid, true);
    ext.trap_ctx_vaddr = tc_addr;
    task.init_task_ext(ext);
    process::spawn_user_task(task, &child_pcb);
    if let Some(vfork) = vfork { vfork.wait(); }

    Ok(child_pid as isize)
}

fn read_cstr_array(
    guard: &axstd::sync::MutexGuard<'_, ProcessControlBlock>,
    ptr: usize,
    limit: usize,
) -> AxResult<Vec<String>> {
    crate::uaccess::read_c_string_array(&guard.aspace.lock(), ptr, limit, 4096)
}

fn push_stack_bytes(aspace: &mut axmm::AddrSpace, sp: &mut usize, data: &[u8]) -> AxResult<usize> {
    *sp -= data.len();
    crate::uaccess::copy_to_user(aspace, *sp, data)?;
    Ok(*sp)
}

#[allow(clippy::too_many_arguments)]
fn build_initial_stack(
    aspace: &mut axmm::AddrSpace,
    argv: &[String],
    envp: &[String],
    path: &str,
    main_entry: usize,
    phdr: usize,
    phent: u16,
    phnum: u16,
    interp_base: usize,
) -> AxResult<usize> {
    let mut sp = layout::user_stack_top().as_usize();

    let mut argv_addr = Vec::with_capacity(argv.len());
    for s in argv.iter().rev() {
        let mut b = s.as_bytes().to_vec();
        b.push(0);
        argv_addr.push(push_stack_bytes(aspace, &mut sp, &b)?);
    }
    argv_addr.reverse();

    let mut envp_addr = Vec::with_capacity(envp.len());
    for s in envp.iter().rev() {
        let mut b = s.as_bytes().to_vec();
        b.push(0);
        envp_addr.push(push_stack_bytes(aspace, &mut sp, &b)?);
    }
    envp_addr.reverse();

    let platform = b"riscv64\0";
    let platform_addr = push_stack_bytes(aspace, &mut sp, platform)?;

    let mut execfn = path.as_bytes().to_vec();
    execfn.push(0);
    let execfn_addr = push_stack_bytes(aspace, &mut sp, &execfn)?;

    // AT_RANDOM: 16 bytes from the kernel RNG (`/dev/urandom` 的同一份熵源，
    // 见 `crate::drivers::chardev::random_bytes`)。glibc 用它初始化栈保护
    // 与指针混淆的种子，所以必须与 `getrandom(2)` 同源。
    sp -= 16;
    let mut rnd = [0u8; 16];
    crate::drivers::chardev::random_bytes(&mut rnd);
    let random_addr = sp;
    crate::uaccess::copy_to_user(aspace, sp, &rnd)?;

    let mut words: Vec<u64> = Vec::new();
    words.push(argv.len() as u64);
    for a in &argv_addr {
        words.push(*a as u64);
    }
    words.push(0);
    for a in &envp_addr {
        words.push(*a as u64);
    }
    words.push(0);

    let aux = [
        (3u64, phdr as u64),       // AT_PHDR
        (4, phent as u64),         // AT_PHENT
        (5, phnum as u64),         // AT_PHNUM
        (6, 4096),                 // AT_PAGESZ
        (7, interp_base as u64),   // AT_BASE
        (8, 0),                    // AT_FLAGS
        (9, main_entry as u64),    // AT_ENTRY
        (11, 0),                   // AT_UID
        (12, 0),                   // AT_EUID
        (13, 0),                   // AT_GID
        (14, 0),                   // AT_EGID
        (15, platform_addr as u64), // AT_PLATFORM
        (16, 0),                   // AT_HWCAP
        (17, 100),                 // AT_CLKTCK
        (23, 0),                   // AT_SECURE
        (25, random_addr as u64),  // AT_RANDOM
        (31, execfn_addr as u64),  // AT_EXECFN
        (0, 0),                    // AT_NULL
    ];
    for (k, v) in aux {
        words.push(k);
        words.push(v);
    }

    sp &= !15;
    sp -= words.len() * 8;
    let mut bytes = Vec::with_capacity(words.len() * 8);
    for w in words {
        bytes.extend_from_slice(&w.to_le_bytes());
    }
    crate::uaccess::copy_to_user(aspace, sp, &bytes)?;
    Ok(sp)
}

struct ExecImage {
    path: String,
    bytes: Arc<Vec<u8>>,
    backing: process::ExecBacking,
}

impl ExecImage {
    fn open(fs: &memfs::FileSystem, path: &str, cred: &crate::cred::Cred) -> AxResult<Option<Self>> {
        let (bytes, backing) = if let Some(file) = fs.open_file(path) {
            file.metadata().check_execute(cred)?;
            let access = file.acquire(memfs::FileUse::Execute, false)?;
            let bytes = file.read_all().ok_or(AxError::NotFound)?;
            (Arc::new(bytes), process::ExecBacking::File(access))
        } else {
            let Some(meta) = fs.metadata(path) else { return Ok(None); };
            meta.check_execute(cred)?;
            let Some(data) = fs.read_all(path) else { return Ok(None); };
            let bytes = Arc::new(data);
            (bytes.clone(), process::ExecBacking::Embedded(bytes))
        };
        Ok(Some(Self { path: String::from(path), bytes, backing }))
    }
}

fn find_executable(resolved: &memfs::ResolvedPath, envp: &[String]) -> AxResult<Option<ExecImage>> {
    let path = resolved.name.as_str();
    let cred = current_pcb().lock().model.cred.clone();
    if let Some(image) = ExecImage::open(&resolved.file_system, path, &cred)? {
        return Ok(Some(image));
    }
    if path.contains('/') {
        return Ok(None);
    }
    let mut dirs: Vec<String> = Vec::new();
    for e in envp {
        if let Some(v) = e.strip_prefix("PATH=") {
            for d in v.split(':') {
                if !d.is_empty() {
                    dirs.push(String::from(d));
                }
            }
        }
    }
    dirs.push(String::from("/bin"));
    dirs.push(String::from("/usr/bin"));
    for d in dirs {
        let cand = alloc::format!("{}/{}", d, path);
        if let Ok(resolved) = resolve_at(AT_FDCWD as usize, &cand) {
            if let Some(image) = ExecImage::open(&resolved.file_system, &resolved.name, &cred)? {
                return Ok(Some(image));
            }
        }
    }
    Ok(None)
}

/// Resolve an executable, expanding script arguments as the interpreter expects.
///
/// Keep the original script spelling in argv, including when the executable
/// path was resolved through a symlink. A plain text file is ENOEXEC so user
/// space can choose whether to interpret it as a shell script.
fn resolve_exec_image(
    mut filename: String,
    mut argv: Vec<String>,
    envp: &[String],
) -> AxResult<(ExecImage, Vec<String>)> {
    const SHEBANG_MAX_BYTES: usize = 256;
    const SHEBANG_MAX_DEPTH: usize = 4;

    for _ in 0..=SHEBANG_MAX_DEPTH {
        let resolved = resolve_at(AT_FDCWD as usize, &filename)?;
        let current = if resolved.name.starts_with("/proc/") {
            let pcb = current_pcb();
            let guard = pcb.lock();
            if crate::procfs::is_self_exe(&guard, &resolved.name) {
                let backing = guard.exe_backing.clone().ok_or(AxError::NotFound)?;
                let name = guard.exe_path.lock().clone();
                Some((name, backing, guard.model.cred.clone()))
            } else { None }
        } else { None };
        let image = if let Some((path, backing, cred)) = current {
            ExecImage { path, bytes: backing.reexec(&cred)?, backing }
        } else {
            find_executable(&resolved, envp)?.ok_or(AxError::NotFound)?
        };
        let data = image.bytes.as_slice();
        if data.starts_with(b"\x7fELF") {
            return Ok((image, argv));
        }
        let prefix = data[..data.len().min(SHEBANG_MAX_BYTES)]
            .strip_prefix(b"#!")
            .ok_or_else(|| linux_err(LinuxError::ENOEXEC))?;
        let line_len = match prefix.iter().position(|&byte| byte == b'\n') {
            Some(len) => len,
            None if data.len() < SHEBANG_MAX_BYTES => prefix.len(),
            None => return Err(linux_err(LinuxError::ENOEXEC)),
        };
        let line = core::str::from_utf8(&prefix[..line_len])
            .map_err(|_| linux_err(LinuxError::ENOEXEC))?
            .trim_matches([' ', '\t']);
        if line.is_empty() || line.contains('\0') {
            return Err(linux_err(LinuxError::ENOEXEC));
        }

        let (interpreter, argument) = line
            .split_once([' ', '\t'])
            .map_or((line, ""), |(path, arg)| {
                (path, arg.trim_start_matches([' ', '\t']))
            });
        let interpreter = String::from(interpreter);
        let mut interpreter_argv = Vec::with_capacity(argv.len() + 2);
        interpreter_argv.push(interpreter.clone());
        if !argument.is_empty() {
            interpreter_argv.push(String::from(argument));
        }
        interpreter_argv.push(filename);
        interpreter_argv.extend(argv.into_iter().skip(1));
        filename = interpreter;
        argv = interpreter_argv;
    }
    Err(linux_err(LinuxError::ELOOP))
}

/// Locate the ELF interpreter.  The competition disk keeps glibc/musl DSOs
/// under `/glibc/lib` and `/musl/lib` instead of the literal `/lib` recorded
/// in PT_INTERP, so search both layouts.
fn find_loader(
    interp: &str,
    mut lookup: impl FnMut(&str) -> AxResult<Option<(String, Vec<u8>)>>,
) -> AxResult<(String, Vec<u8>)> {
    if let Some(loader) = lookup(interp)? { return Ok(loader); }
    let base = interp.rsplit('/').next().unwrap_or(interp);
    for dir in ["/glibc/lib", "/musl/lib", "/lib", "/usr/lib", "/lib64"] {
        let path = alloc::format!("{dir}/{base}");
        if let Some(loader) = lookup(&path)? { return Ok(loader); }
    }
    if matches!(
        interp,
        "/lib/ld-musl-riscv64-sf.so.1" | "/lib64/ld-musl-loongarch-lp64d.so.1"
    ) {
        if let Some(loader) = lookup("/musl/lib/libc.so")? { return Ok(loader); }
    }
    Err(AxError::NotFound)
}

/// exec must resolve both the program and its runtime linker in the caller's filesystem.
fn process_loader(path: &str) -> AxResult<Option<(String, Vec<u8>)>> {
    let resolved = match resolve_at(AT_FDCWD as usize, path) {
        Ok(path) => path,
        Err(AxError::NotFound) => return Ok(None),
        Err(error) => return Err(error),
    };
    let Some(meta) = resolved.file_system.metadata(&resolved) else { return Ok(None); };
    if meta.is_dir || !meta.allows(&current_pcb().lock().model.cred, 1) {
        return Err(AxError::PermissionDenied);
    }
    Ok(resolved.file_system.read_all(&resolved).map(|bytes| (resolved.name, bytes)))
}

fn exec_loader(interp: &str) -> AxResult<(String, Vec<u8>)> {
    let root = current_pcb().lock().fs_context.lock().root.resolved()?;
    if root.name == "/" && root.file_system.same_as(&memfs::FileSystem::default()) {
        return find_loader(interp, process_loader);
    }
    process_loader(interp)?.ok_or(AxError::NotFound)
}

/// Load an initial user program (also used by the test harness) and build a
/// real Linux initial stack containing argv/envp/auxv.
pub fn setup_initial_elf(
    aspace: &mut axmm::AddrSpace,
    elf_data: &[u8],
    argv: &[String],
    envp: &[String],
    path: &str,
) -> AxResult<(VirtAddr, VirtAddr, VirtAddr)> {
    use axhal::paging::MappingFlags;
    let stack_base = VirtAddr::from_usize(
        layout::user_stack_top().as_usize() - layout::USER_STACK_SIZE,
    );
    aspace.map_alloc(
        stack_base,
        layout::USER_STACK_SIZE,
        MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER,
        false,
    )?;

    let main_type = crate::elf_loader::elf_type(elf_data)?;
    let main_bias = if main_type == 3 { 0x1_0000 } else { 0 };
    let main_img = crate::elf_loader::load_elf_image(path, elf_data, aspace, main_bias)?;

    let (entry, interp_base) = if let Some(interp) = main_img.interp.clone() {
        let (loader_path, interp_data) = find_loader(&interp, |p| Ok(memfs::read_all(p).map(|data| (String::from(p), data))))?;
        let itype = crate::elf_loader::elf_type(&interp_data)?;
        let ibias = if itype == 3 { 0x4000_0000 } else { 0 };
        let img = crate::elf_loader::load_elf_image(&loader_path, &interp_data, aspace, ibias)?;
        (img.entry, ibias)
    } else {
        (main_img.entry, 0)
    };

    let sp = build_initial_stack(
        aspace,
        argv,
        envp,
        path,
        main_img.entry.as_usize(),
        main_img.phdr.as_usize(),
        main_img.phent,
        main_img.phnum,
        interp_base,
    )?;
    Ok((entry, VirtAddr::from_usize(sp), main_img.heap_base))
}

/// sys_execve: Replace the current process with a new program.
///
/// 阶段 7：`execve()` is where three "combination-only" POSIX details show up at
/// once, because the process keeps its PID and its descriptor table but gets a
/// brand-new address space:
///
/// * **CLOEXEC** -- every descriptor opened with `O_CLOEXEC`/`SOCK_CLOEXEC`/
///   `F_DUPFD_CLOEXEC`/`fcntl(F_SETFD)` is closed here (see
///   [`process::FdTable::close_on_exec`]); everything else is inherited, so a
///   shell can `exec` with `0/1/2` redirected and a server keeps its listening
///   socket unless it asked for the opposite.
/// * **signal dispositions** -- caught signals fall back to `SIG_DFL`,
///   `SIG_IGN` stays ignored, `sa_flags`/`sa_mask`/`sa_restorer` are cleared, the
///   alternate signal stack is disabled and pending signals are dropped (their
///   handlers belonged to the old image). The *signal mask* is preserved, as
///   POSIX requires.
/// * **fd table identity** -- threads keep sharing it; no copying happens here.
fn sys_execve(path_ptr: usize, argv_ptr: usize, envp_ptr: usize) -> AxResult<isize> {
    replace_process_image(path_ptr, argv_ptr, envp_ptr)?;
    // trap_return never unwinds this stack. Keep every owned loader buffer
    // and PCB reference in the fallible function above so success drops them.
    crate::trap::trap_return();
}

fn replace_process_image(path_ptr: usize, argv_ptr: usize, envp_ptr: usize) -> AxResult<()> {
    let pcb = current_pcb();
    let (path, argv, envp) = {
        let guard = pcb.lock();
        (
            read_user_string(&guard, path_ptr, 4096)?,
            read_cstr_array(&guard, argv_ptr, 256)?,
            read_cstr_array(&guard, envp_ptr, 256)?,
        )
    };
    let execfn = path;
    let (image, argv) = resolve_exec_image(execfn.clone(), argv, &envp)?;
    let ExecImage { path, bytes: elf_data, backing } = image;
    axlog::info!("execve: path={}, argc={}, envc={}", path, argv.len(), envp.len());

    let mut new_aspace = axmm::new_user_aspace(
        layout::user_space_base(),
        layout::user_space_size(),
    )?;
    crate::trap::map_trampoline_to_user(&mut new_aspace);

    let stack_base = VirtAddr::from_usize(
        layout::user_stack_top().as_usize() - layout::USER_STACK_SIZE,
    );
    new_aspace.map_alloc(
        stack_base,
        layout::USER_STACK_SIZE,
        axhal::paging::MappingFlags::READ
            | axhal::paging::MappingFlags::WRITE
            | axhal::paging::MappingFlags::USER,
        false,
    )?;

    let main_type = crate::elf_loader::elf_type(&elf_data)?;
    let main_bias = if main_type == 3 { 0x1_0000 } else { 0 };
    let main_img = crate::elf_loader::load_elf_image(&path, &elf_data, &mut new_aspace, main_bias)?;

    let (entry_point, interp_base) = if let Some(interp) = main_img.interp.clone() {
        let (loader_path, interp_data) = exec_loader(&interp)?;
        let itype = crate::elf_loader::elf_type(&interp_data)?;
        let ibias = if itype == 3 { 0x4000_0000 } else { 0 };
        let img = crate::elf_loader::load_elf_image(&loader_path, &interp_data, &mut new_aspace, ibias)?;
        axlog::info!("execve: interpreter {} at bias={:#x}", interp, ibias);
        (img.entry, ibias)
    } else {
        (main_img.entry, 0)
    };

    let stack_sp = build_initial_stack(
        &mut new_aspace,
        &argv,
        &envp,
        &execfn,
        main_img.entry.as_usize(),
        main_img.phdr.as_usize(),
        main_img.phent,
        main_img.phnum,
        interp_base,
    )?;

    let page_table_root = new_aspace.page_table_root().as_usize() as u64;
    use axhal::paging::MappingFlags;
    new_aspace.map_alloc(
        layout::trap_context_base(),
        4096,
        MappingFlags::READ | MappingFlags::WRITE,
        true,
    )?;
    new_aspace.map_alloc(
        layout::sigtrampoline(),
        4096,
        MappingFlags::READ | MappingFlags::EXECUTE | MappingFlags::USER,
        true,
    )?;
    // 跳板字节来自架构层（唯一一份；以前这里写死了 RISC-V 的
    // `li a7,139; ecall`，龙芯上 execve 之后一旦用信号处理函数就 SIGILL）。
    let sigreturn_code = crate::trap::sigreturn_trampoline();
    new_aspace.write(layout::sigtrampoline(), &sigreturn_code)?;

    let trap_ctx = TrapContext::app_init_context(
        entry_point.as_usize(),
        stack_sp,
        axmm::kernel_page_table_root().as_usize(),
        0,
        crate::trap::trap_handler as usize,
    );
    new_aspace.write(layout::trap_context_base(), unsafe {
        core::slice::from_raw_parts(
            &trap_ctx as *const _ as *const u8,
            core::mem::size_of::<TrapContext>(),
        )
    })?;

    robust::cleanup(&pcb);
    let vfork = {
        let mut guard = pcb.lock();
        // 维度一/三：`execve` 保留什么 —— 凭证、rlimit、会话、nice、
        // subreaper、CPU 记账都跨 exec 存活；停机状态清空；ptrace 追踪关系
        // 保留（`PTRACE_TRACEME` 之后 exec 仍然被追踪，这正是"追踪器能看到
        // exec 后的 SIGTRAP"的基础）。
        let kept = guard.model.exec_keep();
        guard.model = kept;
        guard.model.task_comm = Some(process::executable_comm(&execfn));
        #[cfg(target_arch = "riscv64")]
        {
            let ordinary = match &backing {
                process::ExecBacking::File(access) => {
                    let mode = access.file.metadata();
                    mode.mode & 0o6000 == 0 && mode.allows(&guard.model.cred, 4)
                }
                _ => true,
            };
            guard.model.dumpable.store(ordinary, Ordering::Release);
        }
        guard.thread_group.lock().has_execed = true;
        // The new image leaves any address space shared by CLONE_VM peers.
        // Only the old address space's last live owner drops its attachments.
        let old_attachments = core::mem::take(&mut guard.shm_attachments);
        old_attachments.lock().record_owner(guard.tgid as i32);
        crate::task::release_current_thread_trap_page(&guard);
        guard.aspace = Arc::new(axstd::sync::Mutex::new(new_aspace));
        drop(old_attachments);
        guard.page_table_root = Arc::new(axstd::sync::Mutex::new(page_table_root));
        guard.heap_base = main_img.heap_base;
        guard.brk = main_img.heap_base;
        guard.mmap_top = main_img.heap_base;
        // 阶段 6：the old address space is gone, so a tid word recorded there is
        // meaningless (and probably unmapped) — drop it, like Linux does when the
        // memory map is replaced.
        guard.clear_child_tid = 0;
        guard.user_stack_base = VirtAddr::from_usize(
            layout::user_stack_top().as_usize() - layout::USER_STACK_SIZE,
        );
        guard.user_stack_size = layout::USER_STACK_SIZE;
        // CLONE_VM/vfork may still have a peer running the previous image.
        guard.exe_path = Arc::new(Mutex::new(path));
        guard.exe_backing = Some(backing);
        guard.thread_group.lock().parent_signal = crate::task::SIGCHLD;
        guard.argv = Arc::new(Mutex::new(argv));

        // An exec unshares a CLONE_FILES table before applying close-on-exec.
        guard.unshare_files();
        guard.fd_table.lock().close_on_exec();

        // Install this image's dispositions without changing a CLONE_SIGHAND
        // peer. Ignored signals remain ignored, caught signals become default.
        let mut actions = *guard.signal_actions.lock();
        for action in &mut actions {
            let ignored = action.handler == 1;
            *action = process::SigAction::default();
            if ignored { action.handler = 1; }
        }
        guard.signal_actions = Arc::new(Mutex::new(actions));
        *guard.sig_stack.lock() = process::SigStackInfo::default();
        guard.suspend_saved_mask = None;
        // exec retains the task's signal mask and pending signals.
        guard.vfork_completion.take()
    };
    if let Some(vfork) = vfork { vfork.release(); }

    // The new address space maps the trap-context page at the default
    // location again; tell this task (and only this task) about it.
    crate::task::set_current_trap_ctx_vaddr(layout::trap_context_base());

    Ok(())
}

fn wait_for_child(who: process::ChildSelector, flags: u32) -> AxResult<Option<process::ChildEvent>> {
    let pcb = current_pcb();
    let (parent, tid, queue) = {
        let p = pcb.lock();
        (p.tgid, p.pid, p.wait_queue.clone())
    };
    loop {
        let event = process::process_manager().lock().wait_child(parent, tid, &who, flags)
            .map_err(linux_err)?;
        if event.is_some() || flags & process::WNOHANG != 0 { return Ok(event); }
        if crate::task::pending_group_exit_code().is_some() || crate::task::has_interrupting_signal() {
            return Err(linux_err(LinuxError::EINTR));
        }
        // The timeout covers notifications between the table scan and parking.
        queue.wait_timeout(core::time::Duration::from_millis(5));
    }
}

fn current_wait_group() -> process::ChildSelector {
    process::ChildSelector::Group(current_pcb().lock().thread_group.lock().pgid)
}

fn write_child_rusage(ptr: usize, event: &process::ChildEvent) -> AxResult<()> {
    if ptr == 0 { return Ok(()); }
    let mut usage = [0u8; 144];
    for (offset, ticks) in [(0, event.user_ticks), (16, event.system_ticks)] {
        usage[offset..offset + 8].copy_from_slice(&(ticks / 100).to_le_bytes());
        usage[offset + 8..offset + 16].copy_from_slice(&((ticks % 100) * 10_000).to_le_bytes());
    }
    write_user_bytes(&current_pcb().lock(), ptr, &usage)
}

fn sys_waitpid(pid: i32, status: usize, flags: u32, usage: usize) -> AxResult<isize> {
    use process::{ChildSelector, WCLONE, WALL, WCONTINUED, WEXITED, WNOHANG, WNOTHREAD, WSTOPPED};
    if flags & !(WSTOPPED | WCONTINUED | WNOHANG | WCLONE | WALL | WNOTHREAD) != 0 {
        return Err(AxError::InvalidInput);
    }
    let who = match pid {
        i32::MIN => return Err(linux_err(LinuxError::ESRCH)),
        -1 => ChildSelector::Any,
        0 => current_wait_group(),
        x if x > 0 => ChildSelector::Process(x as Pid),
        x => ChildSelector::Group((-x) as Pid),
    };
    let Some(event) = wait_for_child(who, flags | WEXITED)? else { return Ok(0) };
    if status != 0 { write_user_u32(&current_pcb().lock(), status, event.wait_status())?; }
    write_child_rusage(usage, &event)?;
    Ok(event.pid as isize)
}

fn sys_waitid(kind: i32, id: i32, info: usize, flags: u32, usage: usize) -> AxResult<isize> {
    use process::{ChildSelector, WCLONE, WALL, WCONTINUED, WEXITED, WNOHANG, WNOTHREAD, WNOWAIT, WSTOPPED};
    let events = WEXITED | WSTOPPED | WCONTINUED;
    if flags & events == 0 || flags & !(events | WNOHANG | WNOWAIT | WCLONE | WALL | WNOTHREAD) != 0 {
        return Err(AxError::InvalidInput);
    }
    let who = match (kind, id) {
        (0, _) => ChildSelector::Any,
        (1, id) if id > 0 => ChildSelector::Process(id as Pid),
        (2, 0) => current_wait_group(),
        (2, id) if id > 0 => ChildSelector::Group(id as Pid),
        // This kernel has no pidfd-producing syscall yet.
        (3, id) if id >= 0 => return Err(AxError::BadFileDescriptor),
        _ => return Err(AxError::InvalidInput),
    };
    let mut siginfo = [0u8; 128];
    if let Some(event) = wait_for_child(who, flags)? {
        siginfo[0..4].copy_from_slice(&(crate::task::SIGCHLD as i32).to_le_bytes());
        siginfo[8..12].copy_from_slice(&event.code.to_le_bytes());
        siginfo[16..20].copy_from_slice(&(event.pid as i32).to_le_bytes());
        siginfo[20..24].copy_from_slice(&event.uid.to_le_bytes());
        siginfo[24..28].copy_from_slice(&event.status.to_le_bytes());
        write_child_rusage(usage, &event)?;
    }
    if info != 0 { write_user_bytes(&current_pcb().lock(), info, &siginfo)?; }
    Ok(0)
}

/// sys_exit: Terminate the current **thread**.
///
/// 阶段 5：只退出调用者这一个线程（`pthread_exit` 的语义）。进程（线程组）只要
/// 还有线程活着就继续存在；要结束整个进程用 [`sys_exit_group`]（libc 的
/// `exit()` 走的就是它）。
fn sys_exit(exit_code: i32) -> AxResult<isize> {
    let pid = current_pid();
    axlog::info!(
        "exit: tgid={} tid={}, exit_code={}",
        current_tgid(),
        pid,
        exit_code
    );
    // 阶段 0：观测进程退出（`task::exit_current_and_run_next` 里还会再记一条
    // 带 tid 的 trace）
    crate::trace_log!(
        "exit: pid{} tid{} code={} syscall",
        pid,
        crate::task::current_tid(),
        exit_code
    );

    // Marks this thread's PCB as a zombie, wakes the parent blocked in `wait4()`
    // and then exits the kernel task. A thread's PCB is freed right away; the
    // leader's PCB is freed when its parent reaps it.
    crate::task::exit_current_and_run_next(exit_code);
}

/// sys_exit_group: Terminate **every** thread of the process.
///
/// Record the group exit request. The status becomes waitable after cleanup.
fn sys_exit_group(exit_code: i32) -> AxResult<isize> {
    let tgid = current_tgid();
    let alive = process::request_group_exit(tgid, exit_code);
    axlog::info!(
        "exit_group: tgid={} tid={} exit_code={}, {} thread(s) in group",
        tgid,
        current_pid(),
        exit_code,
        alive
    );

    crate::task::exit_current_and_run_next(exit_code);
}

/// sys_getpid: Get the ID of the current *process* (thread-group ID).
fn sys_getpid() -> AxResult<isize> {
    Ok(current_tgid() as isize)
}

/// sys_gettid: Get the ID of the current *thread*.
fn sys_gettid() -> AxResult<isize> {
    Ok(crate::task::current_tid() as isize)
}

/// sys_getppid: Get the parent process ID.
fn sys_getppid() -> AxResult<isize> {
    let pcb = current_pcb();
    let ppid = pcb.lock().ppid;
    Ok(ppid as isize)
}

// ============================================================
// 阶段 8: process groups and sessions
// ============================================================

/// sys_setpgid: put process `pid` into process group `pgid`.
///
/// `pid == 0` means "the caller", `pgid == 0` means "the target's own PID" (i.e.
/// "start a new group led by the target"), exactly like Linux. A process may
/// only change its own group or the group of one of its children, the new group
/// must live in the same session, and a session leader cannot change group at
/// all (it would have to leave its own session) -- those are the rules
/// `job control` relies on, and the ones a shell's `setpgid()` calls hit.
fn sys_setpgid(pid: usize, pgid: usize) -> AxResult<isize> {
    let pid = pid as i32;
    let pgid = pgid as i32;
    if pgid < 0 {
        return Err(linux_err(LinuxError::EINVAL));
    }
    let caller = current_tgid();
    let target = if pid == 0 { caller } else { pid as usize };
    let pm = process::process_manager().lock();
    let target_pcb = pm.get(target).ok_or(AxError::NoSuchProcess)?;
    let (target_tgid, target_pgid, target_sid) = {
        let p = target_pcb.lock();
        if p.pid != p.tgid || (p.tgid != caller && p.ppid != caller) {
            return Err(AxError::NoSuchProcess);
        }
        let group = p.thread_group.lock();
        (p.tgid, group.pgid, group.sid)
    };

    if target_tgid != caller && pm.group_of(caller).ok_or(AxError::NoSuchProcess)?.1 != target_sid {
        return Err(linux_err(LinuxError::EPERM));
    }
    let new_pgid = if pgid == 0 { target_tgid } else { pgid as usize };
    let same_session_group = new_pgid == target_tgid || new_pgid == target_pgid
        || pm.pgroup_in_session(new_pgid, target_sid);
    let target_guard = target_pcb.lock();
    let mut group = target_guard.thread_group.lock();
    if target_tgid != caller && group.has_execed {
        return Err(linux_err(LinuxError::EACCES));
    }
    if target_tgid == group.sid || !same_session_group {
        return Err(linux_err(LinuxError::EPERM));
    }
    group.pgid = new_pgid;
    crate::trace_log!(
        "setpgid: pid{} -> pid{} group {} (was {})",
        caller,
        target_tgid,
        new_pgid,
        target_pgid
    );
    Ok(0)
}

/// sys_getpgid: the process group of `pid` (`0` = the caller).
fn sys_getpgid(pid: usize) -> AxResult<isize> {
    let target = if pid == 0 { current_tgid() } else { pid };
    let (pgid, _sid) = process::process_manager()
        .lock()
        .group_of(target)
        .ok_or(AxError::NoSuchProcess)?;
    Ok(pgid as isize)
}

/// sys_getsid: the session of `pid` (`0` = the caller).
fn sys_getsid(pid: usize) -> AxResult<isize> {
    let target = if pid == 0 { current_tgid() } else { pid };
    let (_pgid, sid) = process::process_manager()
        .lock()
        .group_of(target)
        .ok_or(AxError::NoSuchProcess)?;
    Ok(sid as isize)
}

/// sys_setsid: start a new session, with the caller as its leader.
///
/// The caller also becomes the leader of a new process group (its PID is used
/// for both), which is what a shell does when it wants to detach from the
/// terminal's job control. `EPERM` when the caller already leads a group.
fn sys_setsid() -> AxResult<isize> {
    let tgid = current_tgid();
    let pcb = current_pcb();
    // Serialize session identity and group membership with setpgid.
    let mut pm = process::process_manager().lock();
    let mut task = pcb.lock();
    let group = task.thread_group.clone();
    let mut group = group.lock();
    if group.pgid == tgid {
        return Err(linux_err(LinuxError::EPERM));
    }
    let session = pm.session_of(tgid, tgid);
    group.sid = tgid;
    group.pgid = tgid;
    task.model.session = session;
    crate::trace_log!("setsid: pid{} is now session leader (no controlling tty)", tgid);
    Ok(tgid as isize)
}

// ============================================================
// Memory syscalls
// ============================================================

/// mmap flag constants (Linux ABI)
const MAP_SHARED: usize = 0x01;
const MAP_PRIVATE: usize = 0x02;
const MAP_FIXED: usize = 0x10;
const MAP_ANONYMOUS: usize = 0x20;
const MAP_POPULATE: usize = 0x8000;
const MAP_NONBLOCK: usize = 0x10000;
const MAP_FIXED_NOREPLACE: usize = 0x100000;

/// mprotect prot constants (Linux ABI)
const PROT_READ: usize = 0x1;
const PROT_WRITE: usize = 0x2;
const PROT_EXEC: usize = 0x4;

fn user_mapping_flags(prot: usize) -> AxResult<MappingFlags> {
    if prot & !(PROT_READ | PROT_WRITE | PROT_EXEC) != 0 {
        return Err(AxError::InvalidInput);
    }
    let mut flags = MappingFlags::USER;
    if prot & PROT_READ != 0 {
        flags |= MappingFlags::READ;
    }
    if prot & PROT_WRITE != 0 {
        flags |= if cfg!(target_arch = "riscv64") {
            MappingFlags::WRITE
        } else {
            MappingFlags::READ | MappingFlags::WRITE
        };
    }
    if prot & PROT_EXEC != 0 {
        flags |= MappingFlags::EXECUTE;
    }
    Ok(flags)
}

fn mapping_length(length: usize) -> AxResult<usize> {
    crate::uaccess::check_len(length)?;
    if length == 0 {
        return Err(AxError::InvalidInput);
    }
    length
        .checked_add(PAGE_SIZE_4K - 1)
        .map(|size| size & !(PAGE_SIZE_4K - 1))
        .ok_or(AxError::NoMemory)
}

pub(crate) fn user_mapping_range(addr: usize, size: usize) -> AxResult<VirtAddrRange> {
    let start = VirtAddr::from_usize(addr);
    if !start.is_aligned_4k() || start < layout::user_space_base() {
        return Err(AxError::InvalidInput);
    }
    let end = start.checked_add(size).ok_or(AxError::NoMemory)?;
    if end > layout::user_space_top() {
        return Err(AxError::NoMemory);
    }
    if layout::overlaps_reserved_memory(start, end) {
        return Err(AxError::PermissionDenied);
    }
    Ok(VirtAddrRange { start, end })
}

/// sys_brk: Change the program break.
///
/// Returns the resulting break, including when the requested change fails.
fn sys_brk(addr: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let mut pcb_guard = pcb.lock();

    let new_brk = VirtAddr::from_usize(addr);
    let old_brk = pcb_guard.brk;
    if addr == 0 || new_brk < pcb_guard.heap_base || new_brk >= layout::user_space_top() {
        return Ok(old_brk.as_usize() as isize);
    }

    let old_end = old_brk.align_up_4k();
    let new_end = new_brk.align_up_4k();
    {
        let mut attachments = pcb_guard.shm_attachments.lock();
        let mut aspace = pcb_guard.aspace.lock();
        if new_end > old_end {
            let size = new_end - old_end;
            if layout::overlaps_reserved_memory(old_end, new_end)
                || !aspace.future_lock_fits(size, || memory_lock_limit(&pcb_guard))
                || aspace
                    .map_alloc(
                        old_end,
                        size,
                        MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER,
                        false,
                    )
                    .is_err()
            {
                return Ok(old_brk.as_usize() as isize);
            }
            aspace.apply_future_lock(VirtAddrRange { start: old_end, end: new_end });
        } else if new_end < old_end {
            if aspace.unmap(new_end, old_end - new_end).is_err() {
                return Ok(old_brk.as_usize() as isize);
            }
            attachments.remove_range(
                new_end.as_usize()..old_end.as_usize(),
                pcb_guard.tgid as i32,
            );
        }
    }
    pcb_guard.brk = new_brk;
    let (tgid, brk, top) = (pcb_guard.tgid, pcb_guard.brk, pcb_guard.mmap_top);
    drop(pcb_guard);
    // 维度三：堆是**进程**的资源。字段为了不改动所有读取点仍放在 PCB 上，
    // 但每次更新都写穿到线程组 —— 否则 5 个线程能各自 `brk()` 到重叠区域，
    // `malloc()` 就会返回重叠地址（这是"缺正确性"，不是"缺功能"）。
    sync_group_mem(tgid, brk, top);
    Ok(brk.as_usize() as isize)
}

/// sys_mmap: Map memory into the process address space.
///
/// Supports:
/// - MAP_ANONYMOUS: anonymous mapping (no file backing)
/// - MAP_FIXED: map at exact address (unmap existing first)
/// - MAP_FIXED_NOREPLACE: map at exact address only if vacant
/// - MAP_SHARED | MAP_ANONYMOUS: share faulted pages across fork
/// - Private file snapshots and inode-backed shared file mappings
fn sys_mmap(
    addr: usize,
    length: usize,
    prot: usize,
    flags: usize,
    fd: usize,
    offset: usize,
) -> AxResult<isize> {
    const MAP_SHARED_VALIDATE: usize = 0x03;
    const KNOWN_FLAGS: usize =
        0x0f | MAP_FIXED | MAP_ANONYMOUS | MAP_POPULATE | MAP_NONBLOCK | MAP_FIXED_NOREPLACE;
    let anonymous = flags & MAP_ANONYMOUS != 0;
    let kind = flags & 0x0f;
    let pcb = current_pcb();
    let mut pcb_guard = pcb.lock();
    // Linux obtains the file handle before validating length or permissions.
    let entry = if anonymous {
        None
    } else {
        let table = pcb_guard.fd_table.lock();
        let entry = table.get(fd).cloned().ok_or_else(|| {
            if table.get_socket(fd).is_some() { LinuxError::ENODEV.into() }
            else { AxError::BadFileDescriptor }
        })?;
        if entry.flags & process::O_PATH != 0 { return Err(AxError::BadFileDescriptor); }
        Some(entry)
    };
    let aligned_length = mapping_length(length)?;
    let map_flags = user_mapping_flags(prot)?;
    if !matches!(kind, MAP_PRIVATE | MAP_SHARED | MAP_SHARED_VALIDATE) {
        return Err(AxError::InvalidInput);
    }
    if kind == MAP_SHARED_VALIDATE {
        if anonymous { return Err(AxError::InvalidInput); }
        if flags & !KNOWN_FLAGS != 0 { return Err(LinuxError::EOPNOTSUPP.into()); }
    }
    let shared = kind != MAP_PRIVATE;
    let no_replace = flags & MAP_FIXED_NOREPLACE != 0;
    let fixed_range = if flags & MAP_FIXED != 0 || no_replace {
        Some(user_mapping_range(addr, aligned_length)?)
    } else {
        None
    };

    // Validate and stage the file before replacing any existing mapping.
    let mut anonymous_may_write = true;
    let mut mapping_write = None;
    let mut shared_file = None;
    let mut mapped_file = None;
    let mut file = None;
    if let Some(entry) = entry {
        if offset % PAGE_SIZE_4K != 0 { return Err(AxError::InvalidInput); }
        if entry.flags & O_WRONLY != 0
            || shared && map_flags.contains(MappingFlags::WRITE) && entry.flags & O_RDWR == 0
        {
            return Err(AxError::PermissionDenied);
        }
        if matches!(entry.kind, FdKind::Char(node) if node.name == "zero") {
            // The pages are anonymous but the open mode still caps shared mprotect.
            anonymous_may_write = entry.flags & O_RDWR != 0;
        } else if matches!(entry.kind, FdKind::File) {
            offset.checked_add(aligned_length).ok_or(LinuxError::EOVERFLOW)?;
            mapped_file = Some((entry.file_system.mapping_device(), entry.file_metadata().map_or(0, |m| m.ino),
                                entry.path.clone(), entry.file_access.clone()));
            if !shared {
                file = Some(entry.read_file_at(offset as u64, aligned_length)?);
            } else {
                let write_check = entry.check_attr_change();
                if map_flags.contains(MappingFlags::WRITE) { write_check?; }
                let may_write = entry.flags & O_RDWR != 0 && write_check.is_ok();
                match &entry.file {
                    Some(inode) => {
                        let (pages, may_write, lease) = inode.shared_mapping(may_write, map_flags.contains(MappingFlags::WRITE))?;
                        mapping_write = lease;
                        shared_file = Some((pages, offset, may_write));
                    }
                    // Devices without a mapping backend cannot accept shared file writes.
                    None if map_flags.contains(MappingFlags::WRITE) => return Err(LinuxError::ENODEV.into()),
                    None => {
                        let bytes = entry.read_file_at(offset as u64, aligned_length)?;
                        shared_file = Some((Arc::new(axmm::SharedPages::from_bytes(bytes)), 0, false));
                    }
                }
            }
        } else {
            return Err(LinuxError::ENODEV.into());
        }
    }

    let mut attachments = pcb_guard.shm_attachments.lock();
    let mut aspace = pcb_guard.aspace.lock();
    let start = if let Some(range) = fixed_range {
        if no_replace
            && aspace.find_free_area(range.start, aligned_length, range) != Some(range.start)
        {
            return Err(AxError::AlreadyExists);
        }
        range.start
    } else {
        let arena_base = layout::user_mmap_base();
        let arena_top = layout::user_mmap_top();
        let limit = VirtAddrRange { start: arena_base, end: arena_top };
        let find_free = |from: VirtAddr| {
            aspace.find_free_area(from, aligned_length, limit).filter(|&start| {
                start.checked_add(aligned_length).is_some_and(|end| end <= arena_top)
            })
        };
        let hint = VirtAddr::from_usize(addr).align_down_4k();
        let from_hint = if hint >= arena_base && hint < arena_top {
            find_free(hint).filter(|&start| start == hint)
        } else {
            None
        };
        // Search from the high-water mark first, then reuse holes in the arena.
        from_hint
            .or_else(|| {
                let preferred = pcb_guard.mmap_top.max(arena_base);
                if preferred < arena_top {
                    find_free(preferred)
                } else {
                    None
                }
            })
            .or_else(|| find_free(arena_base))
            .ok_or(AxError::NoMemory)?
    };

    if !aspace.future_lock_fits(aligned_length, || memory_lock_limit(&pcb_guard)) {
        return Err(LinuxError::EAGAIN.into());
    }
    if let Some(range) = fixed_range.filter(|_| !no_replace) {
        aspace.unmap(range.start, aligned_length)?;
        attachments.remove_range(
            range.start.as_usize()..range.end.as_usize(),
            pcb_guard.tgid as i32,
        );
    }

    if let Some((device, inode, path, writer)) = mapped_file {
        let file_lifetime = match mapping_write {
            Some(lease) => Some(Arc::new((writer, lease)) as Arc<dyn Send + Sync>),
            None => writer.map(|lease| lease as Arc<dyn Send + Sync>),
        };
        let origin = axmm::FileMapping { base: start, offset, device, inode, path, file_lifetime };
        let shared = shared_file.is_some();
        let backend = match shared_file {
            Some((pages, file_offset, may_write)) => axmm::Backend::new_shared(start, pages, file_offset, may_write),
            None => axmm::Backend::new_alloc(true),
        };
        aspace.map_file(start, aligned_length, map_flags, backend, origin)?;
        if shared {
            crate::shared_file_maps::register(&pcb_guard.aspace);
        }
    } else if shared {
        aspace.map_shared_range(start, aligned_length, map_flags, Arc::new(axmm::SharedPages::new()), 0, anonymous_may_write)?;
    } else {
        aspace.map_alloc(start, aligned_length, map_flags, file.is_some())?;
    }
    let map_end = start + aligned_length;
    if let Some(bytes) = file.filter(|bytes| !bytes.is_empty()) {
        if let Err(err) = aspace.write(start, &bytes) {
            aspace.unmap(start, aligned_length)?;
            return Err(err.into());
        }
    }
    if flags & (MAP_POPULATE | MAP_NONBLOCK) == MAP_POPULATE {
        aspace.populate_mapping(start, aligned_length);
    }
    aspace.apply_future_lock(VirtAddrRange { start, end: map_end });
    drop(aspace);
    drop(attachments);
    if map_end > pcb_guard.mmap_top {
        pcb_guard.mmap_top = map_end;
    }
    let (tgid, top) = (pcb_guard.tgid, pcb_guard.mmap_top);
    let brk = pcb_guard.brk;
    drop(pcb_guard);
    // 维度三：`mmap` 的竞技场指针同样是进程级资源（避免多线程分配重叠）。
    sync_group_mem(tgid, brk, top);

    axlog::debug!(
        "mmap: addr={:#x} -> {:#x}, len={:#x}, prot={}, flags={}, fd={}, offset={:#x}",
        addr, start.as_usize(), aligned_length, prot, flags, fd, offset
    );

    Ok(start.as_usize() as isize)
}

/// Resize a mapped range in place or move it to a different user address.
fn sys_mremap(
    addr: usize,
    old_size: usize,
    new_size: usize,
    flags: usize,
    new_addr: usize,
) -> AxResult<isize> {
    const MAYMOVE: usize = 1;
    const FIXED: usize = 2;
    if flags & !(MAYMOVE | FIXED) != 0
        || (flags & FIXED != 0 && flags & MAYMOVE == 0)
        || !VirtAddr::from_usize(addr).is_aligned_4k()
    {
        return Err(AxError::InvalidInput);
    }

    let old_size = mapping_length(old_size)?;
    let new_size = mapping_length(new_size)?;
    let old = user_mapping_range(addr, old_size).map_err(|_| AxError::BadAddress)?;
    let fixed = if flags & FIXED != 0 {
        let target = user_mapping_range(new_addr, new_size)?;
        if target.overlaps(old) {
            return Err(AxError::InvalidInput);
        }
        Some(target)
    } else {
        None
    };

    let in_place = user_mapping_range(addr, new_size).ok();
    let arena = VirtAddrRange {
        start: layout::user_mmap_base(),
        end: layout::user_mmap_top(),
    };
    let move_area = (flags & MAYMOVE != 0).then_some(arena);
    let pcb = current_pcb();
    let guard = pcb.lock();
    let mut attachments = guard.shm_attachments.lock();
    if (new_size > old_size || fixed.is_some())
        && attachments.overlaps(addr..old.end.as_usize())
    {
        return Err(if move_area.is_some() {
            AxError::OperationNotSupported
        } else {
            AxError::NoMemory
        });
    }
    let mut aspace = guard.aspace.lock();
    let new_start = aspace.remap(old, new_size, in_place, move_area, fixed)?;
    if let Some(target) = fixed {
        attachments.remove_range(target.start.as_usize()..target.end.as_usize(), guard.tgid as i32);
    } else if new_size < old_size {
        attachments.remove_range(addr + new_size..old.end.as_usize(), guard.tgid as i32);
    }
    Ok(new_start.as_usize() as isize)
}

/// sys_munmap: Unmap memory from the process address space.
fn sys_munmap(addr: usize, length: usize) -> AxResult<isize> {
    let aligned_length = mapping_length(length)?;
    let start = user_mapping_range(addr, aligned_length)?.start;
    let pcb = current_pcb();
    let pcb_guard = pcb.lock();
    let mut attachments = pcb_guard.shm_attachments.lock();
    pcb_guard.aspace.lock().unmap(start, aligned_length)?;
    attachments.remove_range(
        start.as_usize()..start.as_usize() + aligned_length,
        pcb_guard.tgid as i32,
    );
    axlog::debug!("munmap: addr={:#x}, len={:#x}", start.as_usize(), aligned_length);
    Ok(0)
}

/// sys_mprotect: Set protection on a region of memory.
///
/// Changes the protection flags for the memory pages in the specified range.
fn sys_mprotect(addr: usize, length: usize, prot: usize) -> AxResult<isize> {
    let aligned_length = mapping_length(length)?;
    let start = user_mapping_range(addr, aligned_length)?.start;
    let map_flags = user_mapping_flags(prot)?;
    let pcb = current_pcb();
    let pcb_guard = pcb.lock();
    let attachments = pcb_guard.shm_attachments.lock();
    attachments.protect(start.as_usize()..start.as_usize() + aligned_length, map_flags)?;
    let mut aspace = pcb_guard.aspace.lock();
    if !aspace.can_access_range(start, aligned_length, MappingFlags::USER) {
        return Err(AxError::NoMemory);
    }
    aspace.protect(start, aligned_length, map_flags)?;

    axlog::debug!(
        "mprotect: addr={:#x}, len={:#x}, prot={} -> flags={:?}",
        start.as_usize(), aligned_length, prot, map_flags
    );

    Ok(0)
}

fn sys_msync(addr: usize, length: usize, flags: usize) -> AxResult<isize> {
    const MS_ASYNC: usize = 1;
    const MS_INVALIDATE: usize = 2;
    const MS_SYNC: usize = 4;
    if addr % PAGE_SIZE_4K != 0 || flags & !(MS_ASYNC | MS_INVALIDATE | MS_SYNC) != 0
        || flags & MS_ASYNC != 0 && flags & MS_SYNC != 0
    {
        return Err(AxError::InvalidInput);
    }
    if length == 0 { return Ok(0); }
    let size = length.checked_add(PAGE_SIZE_4K - 1).ok_or(AxError::NoMemory)? & !(PAGE_SIZE_4K - 1);
    let start = VirtAddr::from_usize(addr);
    let pcb = current_pcb();
    let guard = pcb.lock();
    let aspace = guard.aspace.lock();
    // Regular files in the writable overlay use the same physical pages as
    // their VMAs. All stores are already visible to filesystem reads.
    if !aspace.contains_range(start, size) || !aspace.can_access_range(start, size, MappingFlags::USER) {
        return Err(AxError::NoMemory);
    }
    Ok(0)
}

pub(crate) fn memory_lock_limit(pcb: &ProcessControlBlock) -> u64 {
    if pcb.model.cred.is_root() {
        u64::MAX
    } else {
        pcb.model.rlimits.lock().get(crate::cred::RLIMIT_MEMLOCK).unwrap().cur
    }
}

fn sys_mlockall(flags: u32) -> AxResult<isize> {
    const CURRENT: u32 = 1;
    const FUTURE: u32 = 2;
    const ONFAULT: u32 = 4;
    if flags & (CURRENT | FUTURE) == 0 || flags & !(CURRENT | FUTURE | ONFAULT) != 0 {
        return Err(AxError::InvalidInput);
    }
    let pcb = current_pcb();
    let guard = pcb.lock();
    let limit = memory_lock_limit(&guard);
    if limit == 0 {
        return Err(LinuxError::EPERM.into());
    }
    guard.aspace.lock().lock_all(
        flags & CURRENT != 0,
        flags & FUTURE != 0,
        flags & ONFAULT != 0,
        limit,
    )?;
    Ok(0)
}

fn sys_munlockall() -> AxResult<isize> {
    current_pcb().lock().aspace.lock().unlock_all();
    Ok(0)
}

fn sys_lock_memory(addr: usize, length: usize, flags: usize, lock: bool) -> AxResult<isize> {
    const MLOCK_ONFAULT: usize = 1;
    if flags & !MLOCK_ONFAULT != 0 { return Err(AxError::InvalidInput); }
    if length == 0 { return Ok(0); }
    let start = addr & !(PAGE_SIZE_4K - 1);
    let len = length.checked_add(addr - start).ok_or(AxError::InvalidInput)?;
    let range = user_mapping_range(start, mapping_length(len)?).map_err(|_| AxError::NoMemory)?;
    let pcb = current_pcb();
    let guard = pcb.lock();
    if lock {
        let limit = memory_lock_limit(&guard);
        if limit == 0 { return Err(LinuxError::EPERM.into()); }
        guard.aspace.lock().lock_pages(range, limit, flags & MLOCK_ONFAULT != 0)?;
    } else {
        guard.aspace.lock().unlock_pages(range)?;
    }
    Ok(0)
}

fn sys_mincore(addr: usize, length: usize, output: usize) -> AxResult<isize> {
    if addr % PAGE_SIZE_4K != 0 {
        return Err(AxError::InvalidInput);
    }
    if length == 0 { return Ok(0); }
    let length = mapping_length(length).map_err(|_| AxError::NoMemory)?;
    let range = user_mapping_range(addr, length).map_err(|_| AxError::NoMemory)?;
    let pcb = current_pcb();
    let guard = pcb.lock();
    let resident = guard.aspace.lock().mincore(range)?;
    write_user_bytes(&guard, output, &resident)?;
    Ok(0)
}

fn sys_madvise(addr: usize, length: usize, advice: usize) -> AxResult<isize> {
    const MADV_DONTNEED: usize = 4;
    const MADV_PAGEOUT: usize = 21;
    const MADV_POPULATE_READ: usize = 22;
    const MADV_POPULATE_WRITE: usize = 23;
    if addr % PAGE_SIZE_4K != 0
        || !matches!(advice, 0..=MADV_DONTNEED | 15 | MADV_PAGEOUT | MADV_POPULATE_READ | MADV_POPULATE_WRITE)
    {
        return Err(AxError::InvalidInput);
    }
    if length == 0 { return Ok(0); }
    let len = mapping_length(length)?;
    let range = user_mapping_range(addr, len).map_err(|_| AxError::NoMemory)?;
    let pcb = current_pcb();
    let mut guard = pcb.lock();
    if cfg!(target_arch = "riscv64") && advice == MADV_PAGEOUT && axhal::cpu_num() > 1 {
        if let Some(aspace) = Arc::get_mut(&mut guard.aspace) {
            // SAFETY: CLONE_VM peers own an Arc for as long as they can use this
            // page table. This is its only owner, and the PCB lock prevents new
            // owners. The trap switched to the kernel root and flushed the TLB;
            // user return flushes it again after activating the user root.
            unsafe { aspace.get_mut().page_out_inactive(range)?; }
            return Ok(0);
        }
    }
    let mut aspace = guard.aspace.lock();
    match advice {
        MADV_DONTNEED => aspace.discard_advised_pages(range)?,
        MADV_PAGEOUT => aspace.page_out(range)?,
        MADV_POPULATE_READ | MADV_POPULATE_WRITE => {
            aspace.populate_user_range(range, advice == MADV_POPULATE_WRITE)?;
        }
        // Access-pattern, prefetch and no-hugepage hints may have no effect.
        _ => {
            if !aspace.can_access_range(range.start, len, MappingFlags::USER) {
                return Err(AxError::NoMemory);
            }
        }
    }
    Ok(0)
}

// ============================================================
// I/O syscalls
// ============================================================

fn prepare_user_buffer(
    aspace: &mut AddrSpace,
    start: VirtAddr,
    len: usize,
    access: MappingFlags,
) -> AxResult<()> {
    let end = start.checked_add(len).ok_or(AxError::BadAddress)?;
    let access = access | MappingFlags::USER;
    if end > aspace.end() || !aspace.can_access_range(start, len, access) {
        return Err(AxError::BadAddress);
    }
    let pages = PageIter4K::new(start.align_down_4k(), end.align_up_4k())
        .ok_or(AxError::BadAddress)?;
    for page in pages {
        if aspace.query(page).is_err() && !aspace.handle_page_fault(page, access) {
            return Err(AxError::NoMemory);
        }
    }
    Ok(())
}

/// Copy a user buffer into kernel memory.
///
/// Validates the numeric user range before faulting in readable pages and
/// allocating the kernel buffer.
pub(super) fn read_user_vec(
    pcb_guard: &axstd::sync::MutexGuard<'_, ProcessControlBlock>,
    ptr: usize,
    len: usize,
) -> AxResult<Vec<u8>> {
    if len == 0 {
        return Ok(Vec::new());
    }
    crate::uaccess::check_user_range(ptr, len)?;
    let mut buf = Vec::new();
    buf.try_reserve_exact(len).map_err(|_| AxError::NoMemory)?;
    buf.resize(len, 0);
    let mut aspace = pcb_guard.aspace.lock();
    let start = VirtAddr::from_usize(ptr);
    prepare_user_buffer(&mut aspace, start, len, MappingFlags::READ)?;
    aspace.read(start, &mut buf)?;
    Ok(buf)
}

pub(super) fn write_user_bytes(
    pcb_guard: &axstd::sync::MutexGuard<'_, ProcessControlBlock>,
    ptr: usize,
    data: &[u8],
) -> AxResult<()> {
    if data.is_empty() {
        return Ok(());
    }
    crate::uaccess::check_user_range(ptr, data.len())?;
    let mut aspace = pcb_guard.aspace.lock();
    let start = VirtAddr::from_usize(ptr);
    prepare_user_buffer(&mut aspace, start, data.len(), MappingFlags::WRITE)?;
    aspace.write(start, data)?;
    Ok(())
}

/// Fetch the fd table entry, dropping the PCB lock afterwards.
fn fd_entry_of(fd: usize) -> AxResult<crate::process::FdEntry> {
    let pcb = current_pcb();
    let guard = pcb.lock();
    let mut entry = guard.fd_table.lock().get(fd).cloned().ok_or(AxError::BadFileDescriptor)?;
    entry.flags = entry.effective_flags();
    Ok(entry)
}

// RV64 pollfd is an i32 fd followed by two 16-bit event masks.
const POLLFD_SIZE: usize = 8;
fn poll_fd(
    pcb: &Arc<Mutex<ProcessControlBlock>>,
    fd: i32,
    requested: i16,
    network_available: &mut Option<bool>,
) -> i16 {
    if fd < 0 {
        return 0;
    }
    let fd = fd as usize;
    let (kind, socket) = {
        let guard = pcb.lock();
        let table = guard.fd_table.lock();
        (table.get(fd).map(|entry| entry.kind.clone()), table.get_socket(fd).cloned())
    };
    if let Some(kind) = kind {
        if let FdKind::Epoll(epoll) = kind {
            return if requested & SocketPoll::READ as i16 != 0 && epoll.readable(|kind, events| {
                readiness_for_pcb(&pcb.lock(), kind, events as i16) as u16 as u32
            }) { requested & SocketPoll::READ as i16 } else { 0 };
        }
        return readiness_for_pcb(&pcb.lock(), &kind, requested);
    }
    let Some(socket) = socket else {
        return POLLNVAL;
    };
    if !*network_available.get_or_insert_with(|| crate::net::poll_interfaces().is_ok()) {
        return POLLERR;
    }
    socket.poll().map_or(POLLERR, |status| status.events(requested as u16 as u32) as i16)
}

/// Poll for readiness with a relative monotonic timeout.
/// Keep the temporary mask active through signal selection on EINTR. The
/// signal frame carries the old mask, just as it does for rt_sigsuspend.
fn with_poll_sigmask(
    mask_ptr: usize,
    sigset_size: usize,
    wait: impl FnOnce() -> AxResult<isize>,
) -> AxResult<isize> {
    if mask_ptr == 0 {
        return wait();
    }
    if sigset_size != size_of::<u64>() {
        return Err(AxError::InvalidInput);
    }
    let pcb = current_pcb();
    let previous = {
        let guard = pcb.lock();
        let bytes = read_user_vec(&guard, mask_ptr, size_of::<u64>())?;
        let unmaskable = signal_to_bit(crate::task::SIGKILL) | signal_to_bit(crate::task::SIGSTOP);
        let mut mask = guard.signal_mask.lock();
        let previous = mask.bits();
        mask.set_bits(u64::from_le_bytes(bytes[..].try_into().unwrap()) & !unmaskable);
        previous
    };
    let result = wait();
    if result == Err(linux_err(LinuxError::EINTR)) && crate::task::has_interrupting_signal() {
        pcb.lock().suspend_saved_mask = Some(previous);
    } else {
        pcb.lock().signal_mask.lock().set_bits(previous);
    }
    result
}

/// A single local read endpoint can publish every event this caller watches,
/// including the last writer closing. Other descriptor sets use the poll scan.
fn poll_read_source(pcb: &Arc<Mutex<ProcessControlBlock>>, fds: &[u8])
    -> Option<(Arc<process::MemPipe>, usize)>
{
    if fds.len() != POLLFD_SIZE { return None; }
    let events = i16::from_le_bytes(fds[4..6].try_into().ok()?);
    let read_events = SocketPoll::READ as i16 | SocketPoll::READ_HANG_UP as i16 | POLLIN;
    if events & !read_events != 0 { return None; }
    let fd = i32::from_le_bytes(fds[..4].try_into().ok()?);
    let guard = pcb.lock();
    let table = guard.fd_table.lock();
    let source = match &table.get(usize::try_from(fd).ok()?)?.kind {
        FdKind::PipeRead(p) | FdKind::PipeReadWrite(p) | FdKind::SocketPair { rx: p, .. } => p,
        _ => return None,
    };
    Some((source.clone(), source.read_generation.load(Ordering::Acquire)))
}

/// Register before checking pending signals. A signal arriving before the
/// atomic queue insertion sets the flag, and a later one wakes this exact TID.
fn wait_poll_read(pcb: &Arc<Mutex<ProcessControlBlock>>, source: &process::MemPipe,
    generation: usize, remaining: Option<core::time::Duration>)
{
    let interrupted = Arc::new(core::sync::atomic::AtomicBool::new(false));
    let signals = {
        let guard = pcb.lock();
        let pending = guard.pending_signals.clone();
        pending.lock().io_sleep = Some(process::IoSleep {
            queue: source.read_wait.clone(),
            task: guard.model.task_ref.clone(),
            interrupted: interrupted.clone(),
        });
        pending
    };
    crate::task::stop_self_if_requested();
    if crate::task::pending_group_exit_code().is_none() && !crate::task::has_interrupting_signal() {
        let unchanged = || source.read_generation.load(Ordering::Acquire) == generation
            && !interrupted.load(Ordering::Acquire);
        if let Some(time) = remaining {
            source.read_wait.wait_timeout_if(time, unchanged);
        } else {
            source.read_wait.wait_if(unchanged);
        }
    }
    signals.lock().io_sleep = None;
}

fn sys_ppoll(fds_ptr: usize, nfds: usize, timeout_ptr: usize) -> AxResult<isize> {
    if nfds > process::MAX_FD {
        return Err(AxError::InvalidInput);
    }
    let timeout = if timeout_ptr == 0 {
        None
    } else {
        timeout_ptr.checked_add(16).ok_or(AxError::BadAddress)?;
        Some(read_timespec(timeout_ptr)?)
    };
    let started = axhal::time::monotonic_time();

    let nbytes = nfds * POLLFD_SIZE;
    if nbytes != 0 && (fds_ptr == 0 || fds_ptr.checked_add(nbytes).is_none()) {
        return Err(AxError::BadAddress);
    }
    let pcb = current_pcb();
    let mut fds = read_user_vec(&pcb.lock(), fds_ptr, nbytes)
        .map_err(|_| AxError::BadAddress)?;
    let result = loop {
        let read_source = poll_read_source(&pcb, &fds);
        let mut ready = 0;
        let mut network_available = None;
        for entry in fds.chunks_exact_mut(POLLFD_SIZE) {
            let fd = i32::from_le_bytes(entry[..4].try_into().unwrap());
            let requested = i16::from_le_bytes(entry[4..6].try_into().unwrap());
            let events = poll_fd(&pcb, fd, requested, &mut network_available);
            entry[6..8].copy_from_slice(&events.to_le_bytes());
            if events != 0 {
                ready += 1;
            }
        }
        if ready != 0 {
            break Ok(ready as isize);
        }
        if crate::task::pending_group_exit_code().is_some()
            || crate::task::has_interrupting_signal()
        {
            break Err(linux_err(LinuxError::EINTR));
        }

        let elapsed = axhal::time::monotonic_time().saturating_sub(started);
        let remaining = timeout.map(|limit| limit.saturating_sub(elapsed));
        if remaining.is_some_and(|time| time.is_zero()) { break Ok(0); }
        if let Some((source, generation)) = read_source {
            wait_poll_read(&pcb, &source, generation, remaining);
        } else {
            let tick = core::time::Duration::from_nanos(crate::timer::TICK_INTERVAL_NANOS);
            axtask::sleep(remaining.map_or(tick, |time| time.min(tick)));
        }
    };

    let guard = pcb.lock();
    for (index, entry) in fds.chunks_exact(POLLFD_SIZE).enumerate() {
        write_user_bytes(&guard, fds_ptr + index * POLLFD_SIZE + 6, &entry[6..8])?;
    }
    if let Some(timeout) = timeout.filter(|timeout| !timeout.is_zero()) {
        let elapsed = axhal::time::monotonic_time().saturating_sub(started);
        let remaining = timeout.saturating_sub(elapsed);
        let mut raw = [0; 16];
        raw[..8].copy_from_slice(&(remaining.as_secs() as i64).to_le_bytes());
        raw[8..].copy_from_slice(&(remaining.subsec_nanos() as i64).to_le_bytes());
        // Report the remaining time through the raw ppoll ABI when possible.
        let _ = write_user_bytes(&guard, timeout_ptr, &raw);
    }
    result
}

// The RV64 UAPI uses a naturally aligned u64 in epoll_event.
const EPOLL_EVENT_SIZE: usize = 16;
const EPOLL_CTL_ADD: i32 = 1;
const EPOLL_CTL_DEL: i32 = 2;
const EPOLL_CTL_MOD: i32 = 3;
const EPOLL_SUPPORTED_EVENTS: u32 = SocketPoll::READ
    | SocketPoll::WRITE
    | SocketPoll::ERROR
    | SocketPoll::HANG_UP
    | SocketPoll::READ_HANG_UP
    | POLLPRI as u32
    | EPOLLET
    | EPOLLONESHOT;

fn epoll_from_table(table: &FdTable, fd: usize) -> AxResult<Arc<Epoll>> {
    match table.get(fd).map(|entry| &entry.kind) {
        Some(FdKind::Epoll(epoll)) => Ok(Arc::clone(epoll)),
        Some(_) => Err(AxError::InvalidInput),
        None if table.get_socket(fd).is_some() => Err(AxError::InvalidInput),
        None => Err(AxError::BadFileDescriptor),
    }
}

fn sys_epoll_create1(flags: u32) -> AxResult<isize> {
    if flags & !O_CLOEXEC != 0 {
        return Err(AxError::InvalidInput);
    }
    let pcb = current_pcb();
    let guard = pcb.lock();
    let fd = guard.fd_table.lock().alloc_entry(
        guard.nofile_limit(), O_RDWR | flags,
        String::from("anon_inode:[eventpoll]"),
        FdKind::Epoll(Arc::new(Epoll::new())),
    ).ok_or_else(|| linux_err(LinuxError::EMFILE))?;
    Ok(fd as isize)
}

fn check_epoll_span(aspace: &AddrSpace, ptr: usize, len: usize) -> AxResult<VirtAddr> {
    let end = ptr.checked_add(len).ok_or(AxError::BadAddress)?;
    let address = VirtAddr::from_usize(ptr);
    if ptr == 0 || address < aspace.base() || VirtAddr::from_usize(end) > aspace.end() {
        return Err(AxError::BadAddress);
    }
    Ok(address)
}

/// Prepare one event's user pages, preserving writable copy-on-write mappings.
fn prepare_epoll_event(
    aspace: &mut AddrSpace,
    ptr: usize,
    access: axhal::paging::MappingFlags,
) -> AxResult<VirtAddr> {
    use axhal::paging::MappingFlags;
    let start = check_epoll_span(aspace, ptr, EPOLL_EVENT_SIZE)?;
    let user_access = MappingFlags::USER | access;
    if !aspace.can_access_range(start, EPOLL_EVENT_SIZE, user_access) {
        return Err(AxError::BadAddress);
    }

    // An event covers at most two pages. Populate valid lazy mappings before
    // copying; AddrSpace::write handles COW when the event is written.
    let pte_access = MappingFlags::USER | (access & MappingFlags::READ);
    for endpoint in [start, VirtAddr::from_usize(ptr + EPOLL_EVENT_SIZE - 1)] {
        if aspace.query(endpoint).is_err() && !aspace.handle_page_fault(endpoint, user_access) {
            return Err(AxError::BadAddress);
        }
        let (_, flags, _) = aspace.query(endpoint).map_err(|_| AxError::BadAddress)?;
        if !flags.contains(pte_access) {
            return Err(AxError::BadAddress);
        }
    }
    Ok(start)
}

fn sys_epoll_ctl(epfd: i32, op: i32, fd: i32, event_ptr: usize) -> AxResult<isize> {
    if !matches!(op, EPOLL_CTL_ADD | EPOLL_CTL_MOD | EPOLL_CTL_DEL) {
        return Err(AxError::InvalidInput);
    }
    let pcb = current_pcb();
    let (epoll, target) = {
        let guard = pcb.lock();
        let table = guard.fd_table.lock();
        let epoll = epoll_from_table(&table, epfd as usize)?;
        let target = match table.get_socket(fd as usize) {
            Some(socket) => EpollTarget::Socket(Arc::clone(socket)),
            None => match table.get(fd as usize) {
                None => return Err(AxError::BadFileDescriptor),
                Some(entry) => match &entry.kind {
                    FdKind::Epoll(target) if Arc::ptr_eq(&epoll, target) => {
                        return Err(AxError::InvalidInput);
                    }
                    FdKind::Epoll(target) => EpollTarget::Nested(Arc::clone(target)),
                    _ => EpollTarget::descriptor(entry)?,
                },
            },
        };
        (epoll, target)
    };

    if op == EPOLL_CTL_DEL {
        epoll.delete(fd as usize, &target)?;
        return Ok(0);
    }

    let mut event = [0; EPOLL_EVENT_SIZE];
    {
        let guard = pcb.lock();
        let mut aspace = guard.aspace.lock();
        let address = prepare_epoll_event(&mut aspace, event_ptr, axhal::paging::MappingFlags::READ)?;
        aspace.read(address, &mut event).map_err(|_| AxError::BadAddress)?;
    }
    let events = u32::from_le_bytes(event[..4].try_into().unwrap());
    let data = u64::from_le_bytes(event[8..].try_into().unwrap());
    if events & !EPOLL_SUPPORTED_EVENTS != 0
        || (events & EPOLLET != 0 && !target.tracks_edges())
    {
        return Err(AxError::OperationNotSupported);
    }
    if op == EPOLL_CTL_ADD {
        epoll.add(fd as usize, &target, events, data)?;
    } else {
        epoll.modify(fd as usize, &target, events, data)?;
    }
    Ok(0)
}

fn sys_epoll_pwait(args: [usize; 6], timespec_timeout: bool) -> AxResult<isize> {
    let timeout = if timespec_timeout {
        if args[3] == 0 { None } else { Some(read_timespec(args[3])?) }
    } else {
        let ms = args[3] as i32;
        (ms >= 0).then(|| core::time::Duration::from_millis(ms as u64))
    };
    with_poll_sigmask(args[4], args[5], || {
        epoll_wait(args[0] as i32, args[1], args[2] as i32, timeout)
    })
}

fn epoll_wait(
    epfd: i32,
    events_ptr: usize,
    maxevents: i32,
    timeout: Option<core::time::Duration>,
) -> AxResult<isize> {
    use axhal::paging::MappingFlags;
    let maxevents = usize::try_from(maxevents).map_err(|_| AxError::InvalidInput)?;
    let event_bytes = maxevents.checked_mul(EPOLL_EVENT_SIZE)
        .filter(|&size| size != 0 && size <= i32::MAX as usize)
        .ok_or(AxError::InvalidInput)?;
    let deadline = timeout.map(|t| axhal::time::monotonic_time().saturating_add(t));
    let pcb = current_pcb();
    let (epoll, aspace) = {
        let guard = pcb.lock();
        let epoll = epoll_from_table(&guard.fd_table.lock(), epfd as usize)?;
        let aspace = Arc::clone(&guard.aspace);
        check_epoll_span(&aspace.lock(), events_ptr, event_bytes)?;
        (epoll, aspace)
    };

    loop {
        let delivered = epoll.deliver_ready(maxevents, |kind, requested| {
            readiness_for_pcb(&pcb.lock(), kind, requested as i16) as u16 as u32
        }, |index, event| {
            let ptr = events_ptr + index * EPOLL_EVENT_SIZE;
            let mut raw = [0; EPOLL_EVENT_SIZE];
            raw[..4].copy_from_slice(&event.events.to_le_bytes());
            raw[8..].copy_from_slice(&event.data.to_le_bytes());
            let mut aspace = aspace.lock();
            let address = prepare_epoll_event(&mut aspace, ptr, MappingFlags::WRITE)?;
            aspace.write(address, &raw).map_err(|_| AxError::BadAddress)
        })?;
        if delivered != 0 {
            return Ok(delivered as isize);
        }

        let now = axhal::time::monotonic_time();
        if deadline.is_some_and(|end| end <= now) { return Ok(0); }
        let poll_at = now.saturating_add(core::time::Duration::from_nanos(crate::timer::TICK_INTERVAL_NANOS));
        let wake_at = deadline.map_or(poll_at, |end| end.min(poll_at));
        if crate::task::pending_group_exit_code().is_some()
            || crate::task::has_interrupting_signal()
        {
            return Err(linux_err(LinuxError::EINTR));
        }
        axtask::sleep_until(wake_at.saturating_add(core::time::Duration::from_nanos(
            axhal::time::epochoffset_nanos(),
        )));
    }
}

const CONSOLE_READ_LIMIT: usize = 256;

fn check_stdin_read_access(flags: u32) -> AxResult<()> {
    match flags & (O_WRONLY | O_RDWR) {
        O_RDONLY | O_RDWR => Ok(()),
        _ => Err(AxError::BadFileDescriptor),
    }
}

fn read_console_input(flags: u32, buffer: &mut [u8]) -> AxResult<usize> {
    if buffer.is_empty() {
        return Ok(0);
    }
    loop {
        #[cfg(has_external_irq)]
        let received = crate::irq::read_stdin(buffer);
        #[cfg(not(has_external_irq))]
        let received = axhal::console::read_bytes(buffer);
        if received > 0 {
            return Ok(received);
        }
        if flags & process::O_NONBLOCK != 0 {
            return Err(AxError::WouldBlock);
        }
        if crate::task::pending_group_exit_code().is_some()
            || crate::task::has_interrupting_signal()
        {
            return Err(linux_err(LinuxError::EINTR));
        }
        axtask::yield_now();
    }
}

fn read_console_to_user(flags: u32, buf_ptr: usize, count: usize) -> AxResult<isize> {
    check_stdin_read_access(flags)?;
    let mut buffer = [0; CONSOLE_READ_LIMIT];
    let limit = count.min(buffer.len());
    let received = read_console_input(flags, &mut buffer[..limit])?;
    if received > 0 {
        write_user_bytes(&current_pcb().lock(), buf_ptr, &buffer[..received])?;
    }
    Ok(received as isize)
}

/// Sleep until an I/O object changes state. The sequence closes the race
/// between testing the buffer and enqueuing, and the timed wake checks signals.
pub(super) fn wait_for_io(queue: &axtask::WaitQueue, generation: &AtomicUsize, observed: usize) -> AxResult<()> {
    if crate::task::pending_group_exit_code().is_some() || crate::task::has_interrupting_signal() {
        return Err(linux_err(LinuxError::EINTR));
    }
    let pcb = current_pcb();
    {
        let mut task = pcb.lock();
        if matches!(task.state, ProcessState::Ready | ProcessState::Running) {
            task.state = ProcessState::Blocked;
        }
    }
    queue.wait_timeout_if(core::time::Duration::from_millis(20), || {
        generation.load(Ordering::Acquire) == observed
    });
    let mut task = pcb.lock();
    if task.state == ProcessState::Blocked {
        task.state = ProcessState::Running;
    }
    Ok(())
}

/// Check capacity and commit under the same queue lock. A zero result waits
/// for a reader to release a slot or reports EAGAIN on nonblocking FDs.
fn with_pipe_space(
    pipe: &process::MemPipe, flags: u32,
    mut commit: impl FnMut(&mut process::PipeBuffer, usize) -> AxResult<usize>,
) -> AxResult<usize> {
    loop {
        let generation = pipe.write_generation.load(Ordering::Acquire);
        let mut queue = pipe.buffer.lock();
        if pipe.readers.load(Ordering::Acquire) == 0 {
            drop(queue);
            current_pcb().lock().pending_signals.lock().add(crate::task::SIGPIPE as i32);
            return Err(AxError::BrokenPipe);
        }
        let n = commit(&mut queue, pipe.capacity())?;
        if n != 0 { return Ok(n); }
        drop(queue);
        if flags & process::O_NONBLOCK != 0 { return Err(AxError::WouldBlock); }
        wait_for_io(&pipe.write_wait, &pipe.write_generation, generation)?;
    }
}

fn write_stream_part(pipe: &process::MemPipe, flags: u32, data: &[u8], source: process::PipeWrite) -> AxResult<usize> {
    let n = with_pipe_space(pipe, flags, |queue, capacity| queue.write(capacity, data, source))?;
    pipe.notify_readers();
    Ok(n)
}

fn write_buffered_stream(pipe: &process::MemPipe, flags: u32, data: &[u8]) -> AxResult<isize> {
    if let Some(messages) = &pipe.datagrams { return Ok(messages.send(pipe, flags, data)? as isize); }
    let source = if flags & process::O_DIRECT != 0 { process::PipeWrite::Packet } else { process::PipeWrite::Stream };
    let mut done = 0;
    while done < data.len() {
        match write_stream_part(pipe, flags, &data[done..], source) {
            Ok(n) => done += n,
            Err(error) if done == 0 => return Err(error),
            Err(_) => break,
        }
    }
    Ok(done as isize)
}

fn read_buffered_stream(pipe: &process::MemPipe, flags: u32, count: usize) -> AxResult<Vec<u8>> {
    if count == 0 { return Ok(Vec::new()); }
    if let Some(messages) = &pipe.datagrams { return Ok(messages.receive(pipe, flags, count, false)?.0); }
    loop {
        let generation = pipe.read_generation.load(Ordering::Acquire);
        let mut queue = pipe.buffer.lock();
        if !queue.is_empty() {
            let (data, newly_writable) = queue.read(count, pipe.capacity())?;
            drop(queue);
            if newly_writable { pipe.notify_writers(); }
            return Ok(data);
        }
        if pipe.writers.load(Ordering::Acquire) == 0 { return Ok(Vec::new()); }
        drop(queue);
        if flags & process::O_NONBLOCK != 0 { return Err(AxError::WouldBlock); }
        wait_for_io(&pipe.read_wait, &pipe.read_generation, generation)?;
    }
}

/// Read regular-file data in bounded batches. After a short write or an
/// error, report only the bytes accepted by the destination.
fn sendfile_chunks(input: &process::FdEntry, position: u64, count: usize, packet_pages: bool,
                   mut write: impl FnMut(&[u8], usize) -> AxResult<usize>) -> AxResult<usize> {
    const BATCH: usize = 64 * 1024;
    if position > (i64::MAX as u64).saturating_sub(count as u64) { return Err(AxError::InvalidInput); }
    let mut done = 0;
    while done < count {
        let batch = if packet_pages { PAGE_SIZE_4K - ((position as usize + done) % PAGE_SIZE_4K) } else { BATCH };
        let n = (count - done).min(batch);
        let transfer = input.read_file_at(position + done as u64, n).and_then(|data| {
            if data.is_empty() { return Ok(0); }
            write(&data, done)
        });
        match transfer {
            Ok(written) => {
                done += written;
                if written < n { break; }
            }
            Err(error) if done == 0 => return Err(error),
            Err(_) => break,
        }
    }
    Ok(done)
}

// Linux rechecks sysctl permissions for the task performing the write, even
// on a descriptor opened while privileged. Check before taking the fd cursor.
fn require_file_write(entry: &process::FdEntry) -> AxResult {
    if crate::procfs::is_writable_sysctl(&entry.path) && !current_pcb().lock().model.cred.is_root() {
        return Err(LinuxError::EPERM.into());
    }
    entry.file_system.require_writable()
}

fn with_file_size_limit<T>(operation: impl FnOnce(&memfs::FileSizeLimit) -> AxResult<T>) -> AxResult<T> {
    let (tid, sender, soft) = {
        let pcb = current_pcb();
        let guard = pcb.lock();
        let soft = guard.model.rlimits.lock().get(crate::cred::RLIMIT_FSIZE).unwrap().cur;
        (guard.pid, crate::cred::SigInfo::user(crate::task::SIGXFSZ as i32, guard.tgid as i32, guard.model.cred.uid), soft)
    };
    let limit = memfs::FileSizeLimit::new(soft);
    let result = operation(&limit);
    // Queue the signal after releasing the file and offset locks.
    if limit.exceeded.get() { let _ = crate::task::send_signal_info_to(tid, crate::task::SIGXFSZ, Some(sender)); }
    result
}

/// A splice can retry a short destination write while input remains available.
fn write_file_transfer(output: &process::FdEntry, position: &mut u64, data: &[u8],
                       limit: &memfs::FileSizeLimit) -> AxResult<usize> {
    let mut written = 0;
    while written < data.len() {
        match output.write_file_limited(Some(*position), &data[written..], limit) {
            Ok((0, _)) => break,
            Ok((count, end)) => {
                written += count;
                *position = end;
            }
            Err(error) if written == 0 => return Err(error),
            Err(_) => break,
        }
    }
    Ok(written)
}

fn sendfile_to_file(input: &process::FdEntry, output: &process::FdEntry,
                    explicit: Option<u64>, count: usize, limit: &memfs::FileSizeLimit) -> AxResult<usize> {
    require_file_write(output)?;
    let transfer = |start, dest: &mut u64| {
        if *dest > (i64::MAX as u64).saturating_sub(count as u64) { return Err(AxError::InvalidInput); }
        sendfile_chunks(input, start, count, false, |data, _| {
            write_file_transfer(output, dest, data, limit)
        })
    };
    if let Some(start) = explicit { return transfer(start, &mut output.offset.lock()); }
    if Arc::ptr_eq(&input.offset, &output.offset) {
        let mut pos = output.offset.lock();
        return transfer(*pos, &mut pos);
    }
    // Two threads can transfer in opposite directions between the same two
    // open descriptions. Always take the cursors in the same order.
    let (mut src, mut dest) = if Arc::as_ptr(&input.offset) < Arc::as_ptr(&output.offset) {
        (input.offset.lock(), output.offset.lock())
    } else {
        let dest = output.offset.lock();
        (input.offset.lock(), dest)
    };
    let n = transfer(*src, &mut dest)?;
    *src += n as u64;
    Ok(n)
}

fn transfer_file(out_fd: usize, in_fd: usize, explicit: Option<i64>, count: usize) -> AxResult<usize> {
    let input = fd_entry_of(in_fd)?;
    let output = fd_entry_of(out_fd)?;
    if input.flags & (O_WRONLY | process::O_PATH) != 0 || output.flags & process::O_PATH != 0
        || output.flags & (O_WRONLY | O_RDWR) == 0 {
        return Err(AxError::BadFileDescriptor);
    }
    if !matches!(input.kind, FdKind::File) {
        return Err(if explicit.is_some() { linux_err(LinuxError::ESPIPE) } else { AxError::InvalidInput });
    }
    if output.flags & O_APPEND != 0 || explicit.is_some_and(|pos| pos < 0) || count > isize::MAX as usize {
        return Err(AxError::InvalidInput);
    }
    let explicit = explicit.map(|pos| pos as u64);
    let count = count.min(0x7fff_f000);
    match &output.kind {
        FdKind::File => with_file_size_limit(|limit| sendfile_to_file(&input, &output, explicit, count, limit)),
        FdKind::SocketPair { tx, .. } if tx.datagrams.is_some() => {
            let messages = tx.datagrams.as_ref().unwrap();
            let send = |pos| sendfile_chunks(&input, pos, count, true, |bytes, done| {
                let flags = output.flags | if done == 0 { 0 } else { process::O_NONBLOCK };
                messages.send(tx, flags, bytes)
            });
            if let Some(pos) = explicit { return send(pos); }
            let mut cursor = input.offset.lock();
            let n = send(*cursor)?;
            *cursor += n as u64;
            Ok(n)
        }
        FdKind::PipeWrite(pipe) | FdKind::PipeReadWrite(pipe) => {
            // A broken or full pipe is detected even if the input is at EOF.
            with_pipe_space(pipe, output.flags, |queue, limit| Ok((queue.occupied_capacity() < limit) as usize))?;
            let send = |pos| sendfile_chunks(&input, pos, count, false, |bytes, done| {
                // Once any data is queued, return progress instead of waiting
                // for the reader to create more room.
                let flags = output.flags | if done == 0 { 0 } else { process::O_NONBLOCK };
                write_stream_part(pipe, flags, bytes, process::PipeWrite::File { offset: pos as usize + done })
            });
            if let Some(pos) = explicit { return send(pos); }
            let mut cursor = input.offset.lock();
            let n = send(*cursor)?;
            *cursor += n as u64;
            Ok(n)
        }
        _ => Err(AxError::InvalidInput),
    }
}

fn sys_sendfile(out_fd: usize, in_fd: usize, offset_ptr: usize, count: usize) -> AxResult<isize> {
    if offset_ptr == 0 { return Ok(transfer_file(out_fd, in_fd, None, count)? as isize); }
    let pcb = current_pcb();
    let bytes = read_user_vec(&pcb.lock(), offset_ptr, size_of::<i64>())?;
    let pos = i64::from_le_bytes(bytes[..].try_into().unwrap());
    let result = transfer_file(out_fd, in_fd, Some(pos), count);
    let next = pos + result.as_ref().copied().unwrap_or(0) as i64;
    write_user_bytes(&pcb.lock(), offset_ptr, &next.to_le_bytes())?;
    Ok(result? as isize)
}

fn copy_file_range_at(
    input: &process::FdEntry,
    output: &process::FdEntry,
    source: u64,
    target: u64,
    count: usize,
    limit: &memfs::FileSizeLimit,
) -> AxResult<usize> {
    if source.checked_add(count as u64).is_none() || target.checked_add(count as u64).is_none() {
        return Err(LinuxError::EOVERFLOW.into());
    }
    if source > i64::MAX as u64 || target > i64::MAX as u64 {
        return Err(AxError::InvalidInput);
    }
    let input_meta = input.file_metadata().ok_or(AxError::InvalidInput)?;
    let output_meta = output.file_metadata().ok_or(AxError::InvalidInput)?;
    let available = input_meta.size.saturating_sub(source);
    let count = available.min(count as u64) as usize;
    if target >= limit.bytes && limit.bytes != u64::MAX {
        limit.exceeded.set(true);
        return Err(LinuxError::EFBIG.into());
    }
    let count = limit.allowed(target, count)?;
    let max_file_size = if output.fat_file.is_some() { u32::MAX as u64 } else { i64::MAX as u64 };
    if target >= max_file_size {
        return Err(LinuxError::EFBIG.into());
    }
    let count = (count as u64).min(max_file_size - target) as usize;
    if input_meta.ino == output_meta.ino
        && target + count as u64 > source
        && target < source + count as u64
    {
        return Err(AxError::InvalidInput);
    }
    let count = crate::uaccess::clamp_rw_count(count);
    let mut position = target;
    sendfile_chunks(input, source, count, false, |data, _| {
        let (written, end) = output.write_file_limited(Some(position), data, limit)?;
        position = end;
        Ok(written)
    })
}

fn sys_copy_file_range(
    in_fd: usize,
    in_offset: usize,
    out_fd: usize,
    out_offset: usize,
    count: usize,
    flags: u32,
) -> AxResult<isize> {
    let input = fd_entry_of(in_fd)?;
    let output = fd_entry_of(out_fd)?;
    let pcb = current_pcb();
    let read_offset = |pointer| -> AxResult<Option<u64>> {
        if pointer == 0 { return Ok(None); }
        let data = read_user_vec(&pcb.lock(), pointer, size_of::<i64>())?;
        Ok(Some(u64::from_le_bytes(data.try_into().unwrap())))
    };
    let mut source = read_offset(in_offset)?;
    let mut target = read_offset(out_offset)?;
    if flags != 0 {
        return Err(AxError::InvalidInput);
    }
    if matches!(input.kind, FdKind::Dir) || matches!(output.kind, FdKind::Dir) {
        return Err(LinuxError::EISDIR.into());
    }
    if !matches!(input.kind, FdKind::File) || !matches!(output.kind, FdKind::File) {
        return Err(AxError::InvalidInput);
    }
    if input.flags & (O_WRONLY | process::O_PATH) != 0
        || output.flags & (O_APPEND | process::O_PATH) != 0
        || output.flags & (O_WRONLY | O_RDWR) == 0
    {
        return Err(AxError::BadFileDescriptor);
    }
    if !input.file_system.same_as(&output.file_system) {
        return Err(LinuxError::EXDEV.into());
    }
    output.check_attr_change()?;
    require_file_write(&output)?;

    let copied = with_file_size_limit(|limit| {
        let copy = |src: &mut u64, dst: &mut u64| -> AxResult<usize> {
            let copied = copy_file_range_at(&input, &output, *src, *dst, count, limit)?;
            *src += copied as u64;
            *dst += copied as u64;
            Ok(copied)
        };
        match (source.as_mut(), target.as_mut()) {
            (Some(src), Some(dst)) => copy(src, dst),
            (Some(src), None) => copy(src, &mut output.offset.lock()),
            (None, Some(dst)) => copy(&mut input.offset.lock(), dst),
            (None, None) if Arc::ptr_eq(&input.offset, &output.offset) => {
                let cursor = input.offset.lock();
                // A shared cursor names the same nonempty range on both sides.
                copy_file_range_at(&input, &output, *cursor, *cursor, count, limit)
            }
            (None, None) if Arc::as_ptr(&input.offset) < Arc::as_ptr(&output.offset) => {
                copy(&mut input.offset.lock(), &mut output.offset.lock())
            }
            (None, None) => {
                let mut destination = output.offset.lock();
                copy(&mut input.offset.lock(), &mut destination)
            }
        }
    })?;
    if copied != 0 {
        let write_offset = |pointer, offset: Option<u64>| -> AxResult {
            if let Some(offset) = offset {
                write_user_bytes(&pcb.lock(), pointer, &offset.to_le_bytes())?;
            }
            Ok(())
        };
        // Attempt both copy-outs even if the first offset is read-only.
        let source_result = write_offset(in_offset, source);
        let target_result = write_offset(out_offset, target);
        source_result?;
        target_result?;
    }
    Ok(copied as isize)
}

/// sys_read: Read from a file descriptor.
#[cfg(target_arch = "riscv64")]
fn read_cpu_latency(
    entry: &process::FdEntry,
    buf_ptr: usize,
    count: usize,
    position: Option<u64>,
) -> AxResult<isize> {
    if entry.flags & O_WRONLY != 0 {
        return Err(AxError::BadFileDescriptor);
    }
    let target = crate::drivers::cpu_latency::effective_target().to_ne_bytes();
    let pcb = current_pcb();
    let guard = pcb.lock();
    let mut offset = position.is_none().then(|| entry.offset.lock());
    let start = position.unwrap_or_else(|| **offset.as_ref().unwrap()).min(target.len() as u64) as usize;
    let n = count.min(target.len() - start);
    if n != 0 {
        write_user_bytes(&guard, buf_ptr, &target[start..start + n])?;
        if let Some(offset) = &mut offset {
            **offset += n as u64;
        }
    }
    Ok(n as isize)
}

#[cfg(target_arch = "riscv64")]
fn write_cpu_latency(
    flags: u32,
    request: &crate::drivers::cpu_latency::Request,
    buf_ptr: usize,
    count: usize,
) -> AxResult<isize> {
    if flags & (O_WRONLY | O_RDWR) == 0 {
        return Err(AxError::BadFileDescriptor);
    }
    let pcb = current_pcb();
    let n = count.min(crate::drivers::cpu_latency::MAX_WRITE_INPUT);
    let data = read_user_vec(&pcb.lock(), buf_ptr, n)?;
    request.write(&data)?;
    Ok(count as isize)
}

#[cfg(target_arch = "riscv64")]
fn cpu_latency_positioned_count(offset: i64, count: usize) -> AxResult<usize> {
    let length = i64::try_from(count).map_err(|_| AxError::InvalidInput)?;
    offset.checked_add(length).ok_or(AxError::InvalidInput)?;
    Ok(crate::uaccess::clamp_rw_count(count))
}

fn sys_read(fd: usize, buf_ptr: usize, count: usize) -> AxResult<isize> {
    let count = crate::uaccess::clamp_rw_count(count);
    let entry = match fd_entry_of(fd) {
        Ok(entry) => entry,
        Err(AxError::BadFileDescriptor) if count == 0 => return Ok(0),
        Err(AxError::BadFileDescriptor) => return crate::net::sys_recv(fd, buf_ptr, count, 0),
        Err(error) => return Err(error),
    };
    if entry.flags & process::O_PATH != 0 { return Err(AxError::BadFileDescriptor); }
    #[cfg(target_arch = "riscv64")]
    if entry.open_status.cpu_latency.is_some() {
        return read_cpu_latency(&entry, buf_ptr, count, None);
    }
    if count == 0 && !matches!(entry.kind, FdKind::Stdin | FdKind::Epoll(_) | FdKind::EventFd(_) | FdKind::TimerFd(_)) {
        return Ok(0);
    }

    match entry.kind {
        FdKind::Stdin => read_console_to_user(entry.flags, buf_ptr, count),
        FdKind::Dir => Err(AxError::IsADirectory),
        FdKind::PipeRead(pipe)
        | FdKind::PipeReadWrite(pipe)
        | FdKind::SocketPair { rx: pipe, .. } => {
            let data = read_buffered_stream(&pipe, entry.flags, count)?;
            let pcb = current_pcb();
            let guard = pcb.lock();
            write_user_bytes(&guard, buf_ptr, &data)?;
            Ok(data.len() as isize)
        }
        FdKind::PipeWrite(_) | FdKind::SpecialPath => Err(AxError::BadFileDescriptor),
        FdKind::Stdout | FdKind::StdErr => Err(AxError::BadFileDescriptor),
        // 阶段 8：字符设备 —— 读到什么由驱动决定（EOF / 全零 / 随机字节 /
        // 串口输入），见 `crate::drivers::chardev`。
        FdKind::Char(node) if node.driver.is_tty() => {
            read_console_to_user(entry.flags, buf_ptr, count)
        }
        FdKind::Char(node) => {
            if entry.flags & O_WRONLY != 0 { return Err(AxError::BadFileDescriptor); }
            let mut data = alloc::vec![0u8; count];
            let n = node.driver.read(&mut data)?;
            let n = n.min(count);
            if n > 0 {
                let pcb = current_pcb();
                let guard = pcb.lock();
                write_user_bytes(&guard, buf_ptr, &data[..n])?;
            }
            Ok(n as isize)
        }
        // 阶段 8：块设备 —— fd 偏移就是字节偏移；越界读返回 0（EOF）。
        FdKind::Block(node) => {
            let mut data = alloc::vec![0u8; count];
            let off = *entry.offset.lock();
            let n = node.read_at(off, &mut data)?;
            if n > 0 {
                let pcb = current_pcb();
                let guard = pcb.lock();
                write_user_bytes(&guard, buf_ptr, &data[..n])?;
            }
            *entry.offset.lock() = off + n as u64;
            Ok(n as isize)
        }
        FdKind::File => {
            let content = crate::procfs::read_fd_content(&entry)?;
            let pcb = current_pcb();
            let guard = pcb.lock();
            let mut offset = entry.offset.lock();
            let n = read_file_into_user(&entry, &guard, content, buf_ptr, count, *offset)?;
            *offset += n as u64;
            Ok(n as isize)
        }
        FdKind::EventFd(ref event) => {
            if count < 8 { return Err(AxError::InvalidInput); }
            let value = loop {
                let observed = event.read_generation.load(Ordering::Acquire);
                if let Some(value) = event.try_read() { break value; }
                if entry.effective_flags() & process::O_NONBLOCK != 0 { return Err(AxError::WouldBlock); }
                wait_for_io(&event.wait, &event.read_generation, observed)?;
            };
            write_user_bytes(&current_pcb().lock(), buf_ptr, &value.to_ne_bytes())?;
            Ok(8)
        }
        // 维度四：timerfd —— 读到期的次数。
        FdKind::TimerFd(tf) => {
            if count < 8 { return Err(AxError::InvalidInput); }
            let n = loop {
                let mut state = tf.state.lock();
                let remaining = state.refresh();
                if state.expirations != 0 { break core::mem::take(&mut state.expirations); }
                drop(state);
                if entry.flags & process::O_NONBLOCK != 0 { return Err(AxError::WouldBlock); }
                if crate::task::has_interrupting_signal() || crate::task::pending_group_exit_code().is_some() {
                    return Err(linux_err(LinuxError::EINTR));
                }
                // A different descriptor can rearm the same timer during the wait.
                let delay = if remaining == 0 { 1_000_000 } else { remaining.min(1_000_000) };
                axtask::sleep(core::time::Duration::from_nanos(delay));
            };
            let pcb = current_pcb();
            write_user_bytes(&pcb.lock(), buf_ptr, &n.to_le_bytes())?;
            Ok(8)
        }
        // 维度四：signalfd —— 把 pending 信号读成 `signalfd_siginfo`。
        FdKind::SignalFd(sf) => {
            if count < 128 { return Err(AxError::InvalidInput); }
            let pcb = current_pcb();
            let mut copied = 0usize;
            loop {
                let guard = pcb.lock();
                let mask = sf.mask.load(Ordering::Acquire);
                if let Some(info) = crate::task::take_pending(&guard, mask) {
                    let mut raw = [0u8; 128];
                    raw[0..4].copy_from_slice(&(info.signo as u32).to_le_bytes());
                    raw[8..12].copy_from_slice(&info.code.to_le_bytes());
                    raw[12..16].copy_from_slice(&info.pid.to_le_bytes());
                    raw[16..20].copy_from_slice(&info.uid.to_le_bytes());
                    raw[44..48].copy_from_slice(&(info.value as u32).to_le_bytes());
                    raw[48..56].copy_from_slice(&(info.value as u64).to_le_bytes());
                    let dst = buf_ptr.checked_add(copied).ok_or(AxError::BadAddress)?;
                    write_user_bytes(&guard, dst, &raw)?;
                    copied += raw.len();
                    if count - copied < raw.len() { return Ok(copied as isize); }
                    continue;
                }
                drop(guard);
                if copied > 0 { return Ok(copied as isize); }
                if entry.flags & process::O_NONBLOCK != 0 { return Err(AxError::WouldBlock); }
                if crate::task::has_interrupting_signal() || crate::task::pending_group_exit_code().is_some() {
                    return Err(linux_err(LinuxError::EINTR));
                }
                axtask::sleep(core::time::Duration::from_millis(1));
            }
        }
        FdKind::Epoll(_) => Err(linux_err(LinuxError::EINVAL)),
    }
}

fn read_file_into_user(
    entry: &process::FdEntry,
    pcb: &axstd::sync::MutexGuard<'_, ProcessControlBlock>,
    content: Option<Vec<u8>>,
    buf_ptr: usize,
    count: usize,
    offset: u64,
) -> AxResult<usize> {
    if entry.flags & O_WRONLY != 0 {
        return Err(AxError::BadFileDescriptor);
    }
    #[cfg(target_arch = "riscv64")]
    if content.is_none() && count <= PAGE_SIZE_4K {
        if let Some(n) = read_small_memory_file_into_user(entry, pcb, buf_ptr, count, offset)? {
            return Ok(n);
        }
    }
    let generated;
    let stored;
    let data = if let Some(content) = content {
        generated = content;
        memfs::read_range(&generated, offset, count)
    } else {
        stored = entry.read_file_at(offset, count)?;
        &stored
    };
    if !data.is_empty() {
        write_user_bytes(pcb, buf_ptr, data)?;
    }
    Ok(data.len())
}

#[cfg(target_arch = "riscv64")]
#[inline(never)]
fn read_small_memory_file_into_user(
    entry: &process::FdEntry,
    pcb: &axstd::sync::MutexGuard<'_, ProcessControlBlock>,
    buf_ptr: usize,
    count: usize,
    offset: u64,
) -> AxResult<Option<usize>> {
    let mut buffer = [0u8; PAGE_SIZE_4K];
    let Some(n) = entry.read_memory_file_at(offset, &mut buffer[..count]) else {
        return Ok(None);
    };
    if n != 0 {
        write_user_bytes(pcb, buf_ptr, &buffer[..n])?;
    }
    Ok(Some(n))
}

/// sys_pread64: Read without changing the file offset.
fn sys_pread64(fd: usize, buf_ptr: usize, count: usize, offset: i64) -> AxResult<isize> {
    if offset < 0 {
        return Err(AxError::InvalidInput);
    }
    let entry = positioned_fd_entry(fd)?;
    #[cfg(target_arch = "riscv64")]
    if entry.open_status.cpu_latency.is_some() {
        let count = cpu_latency_positioned_count(offset, count)?;
        return read_cpu_latency(&entry, buf_ptr, count, Some(offset as u64));
    }
    let count = crate::uaccess::clamp_rw_count(count);
    match entry.kind {
        FdKind::File | FdKind::Block(_) if entry.flags & O_WRONLY != 0 => {
            Err(AxError::BadFileDescriptor)
        }
        FdKind::File => {
            let content = crate::procfs::read_fd_content(&entry)?;
            let pcb = current_pcb();
            let guard = pcb.lock();
            let n = read_file_into_user(&entry, &guard, content, buf_ptr, count, offset as u64)?;
            Ok(n as isize)
        }
        // 阶段 8：块设备上的 `pread` 用参数里的偏移，而不是 fd 的游标
        // （这正是 `pread` 与 `read` 的唯一区别）。
        FdKind::Block(node) => {
            let mut data = alloc::vec![0u8; count];
            let n = node.read_at(offset as u64, &mut data)?;
            if n > 0 {
                let pcb = current_pcb();
                let guard = pcb.lock();
                write_user_bytes(&guard, buf_ptr, &data[..n])?;
            }
            Ok(n as isize)
        }
        FdKind::PipeWrite(_) => Err(AxError::BadFileDescriptor),
        FdKind::Stdin | FdKind::PipeRead(_) | FdKind::PipeReadWrite(_) | FdKind::SocketPair { .. } => {
            Err(linux_err(LinuxError::ESPIPE))
        }
        _ => sys_read(fd, buf_ptr, count),
    }
}

fn read_iovecs(iov_ptr: usize, iovcnt: usize) -> AxResult<Vec<(usize, usize)>> {
    if iovcnt > crate::uaccess::IOV_MAX {
        return Err(AxError::InvalidInput);
    }
    let pcb = current_pcb();
    let guard = pcb.lock();
    let raw = read_user_vec(&guard, iov_ptr, iovcnt * 16)?;
    drop(guard);

    Ok(raw
        .chunks_exact(16)
        .map(|entry| {
            let base = u64::from_le_bytes(entry[..8].try_into().unwrap()) as usize;
            let len = u64::from_le_bytes(entry[8..].try_into().unwrap()) as usize;
            (base, len)
        })
        .collect())
}

fn sys_fadvise64(fd: usize, offset: i64, len: i64, advice: u32) -> AxResult<isize> {
    let pcb = current_pcb();
    let guard = pcb.lock();
    let table = guard.fd_table.lock();
    let entry = table.get(fd).cloned();
    if entry.is_none() && table.get_socket(fd).is_none() { return Err(AxError::BadFileDescriptor); }
    drop(table);
    drop(guard);
    if let Some(entry) = &entry {
        if entry.flags & process::O_PATH != 0 { return Err(AxError::BadFileDescriptor); }
        if matches!(entry.kind, FdKind::PipeRead(_) | FdKind::PipeWrite(_) | FdKind::PipeReadWrite(_)) {
            return Err(linux_err(LinuxError::ESPIPE));
        }
    }
    if len < 0 || advice > 5 { return Err(AxError::InvalidInput); }
    if let Some(file) = entry.and_then(|e| e.file) {
        if matches!(advice, 3 | 4) { file.advise(offset as u64, len as u64, advice); }
    }
    Ok(0)
}

fn positioned_fd_entry(fd: usize) -> AxResult<process::FdEntry> {
    let pcb = current_pcb();
    let guard = pcb.lock();
    let table = guard.fd_table.lock();
    if table.get_socket(fd).is_some() {
        return Err(linux_err(LinuxError::ESPIPE));
    }
    let mut entry = table.get(fd).cloned().ok_or(AxError::BadFileDescriptor)?;
    entry.flags = entry.effective_flags();
    Ok(entry)
}

/// Import the vectors once and cap the whole transfer, not each individual
/// buffer. Native RV64 and LA64 pass the complete signed position in a3.
fn positioned_iovecs(
    iov_ptr: usize,
    iovcnt: usize,
    offset: i64,
) -> AxResult<(Vec<(usize, usize)>, usize)> {
    let mut iovecs = read_iovecs(iov_ptr, iovcnt)?;
    let mut total = 0;
    for (_, len) in &mut iovecs {
        if *len > isize::MAX as usize {
            return Err(AxError::InvalidInput);
        }
        *len = (*len).min(crate::uaccess::MAX_RW_COUNT - total);
        total += *len;
    }
    offset
        .checked_add(total as i64)
        .ok_or(AxError::InvalidInput)?;
    Ok((iovecs, total))
}

/// Copying through page boundaries preserves bytes already transferred if a
/// later portion of a vector points to an inaccessible page.
fn copy_positioned_iovecs(
    iovecs: &[(usize, usize)],
    limit: usize,
    mut copy: impl FnMut(usize, core::ops::Range<usize>) -> AxResult<()>,
) -> AxResult<usize> {
    let mut done = 0;
    for &(mut address, len) in iovecs {
        let mut remaining = len.min(limit - done);
        while remaining != 0 {
            let count = remaining.min(PAGE_SIZE_4K - address % PAGE_SIZE_4K);
            if let Err(error) = copy(address, done..done + count) {
                return if done == 0 { Err(error) } else { Ok(done) };
            }
            address += count;
            done += count;
            remaining -= count;
        }
        if done == limit {
            break;
        }
    }
    Ok(done)
}

fn sys_preadv(fd: usize, iov_ptr: usize, iovcnt: usize, offset: i64) -> AxResult<isize> {
    if offset < 0 {
        return Err(AxError::InvalidInput);
    }
    read_file_vectors(positioned_fd_entry(fd)?, iov_ptr, iovcnt, offset)
}

fn sys_preadv2(fd: usize, iov_ptr: usize, iovcnt: usize, offset: i64, flags: u32) -> AxResult<isize> {
    if flags != 0 {
        return Err(AxError::OperationNotSupported);
    }
    if offset == -1 {
        return sys_readv(fd, iov_ptr, iovcnt);
    }
    sys_preadv(fd, iov_ptr, iovcnt, offset)
}

fn read_file_vectors(
    entry: process::FdEntry,
    iov_ptr: usize,
    iovcnt: usize,
    offset: i64,
) -> AxResult<isize> {
    match entry.kind {
        FdKind::File | FdKind::Block(_) if entry.flags & O_WRONLY != 0 => {
            return Err(AxError::BadFileDescriptor);
        }
        FdKind::File | FdKind::Block(_) => {}
        FdKind::Dir => return Err(AxError::IsADirectory),
        _ => return Err(linux_err(LinuxError::ESPIPE)),
    }
    let (iovecs, count) = positioned_iovecs(iov_ptr, iovcnt, offset.max(0))?;
    if count == 0 {
        return Ok(0);
    }
    let generated = crate::procfs::read_fd_content(&entry)?;
    let pcb = current_pcb();
    let guard = pcb.lock();
    // Keep one shared open-file cursor for the complete vector. Preadv
    // uses an explicit position and does not serialize on the cursor.
    let mut cursor = (offset == -1).then(|| entry.offset.lock());
    let position = cursor.as_deref().copied().unwrap_or(offset as u64);
    if position > (i64::MAX as u64).saturating_sub(count as u64) {
        return Err(AxError::InvalidInput);
    }
    let data = match entry.kind {
        FdKind::Block(node) => {
            let mut data = Vec::new();
            data.try_reserve_exact(count)
                .map_err(|_| AxError::NoMemory)?;
            data.resize(count, 0);
            let n = node.read_at(position, &mut data)?;
            data.truncate(n);
            data
        }
        _ => match generated {
            Some(contents) => memfs::read_range(&contents, position, count).to_vec(),
            None => entry.read_file_at(position, count)?,
        },
    };
    let mut aspace = guard.aspace.lock();
    let read = copy_positioned_iovecs(&iovecs, data.len(), |address, bytes| {
        crate::uaccess::check_user_range(address, bytes.len())?;
        prepare_user_buffer(
            &mut aspace,
            VirtAddr::from_usize(address),
            bytes.len(),
            MappingFlags::WRITE,
        )?;
        crate::uaccess::copy_to_user(&mut aspace, address, &data[bytes])
    })?;
    if let Some(cursor) = &mut cursor {
        **cursor += read as u64;
    }
    Ok(read as isize)
}

fn sys_pwritev(fd: usize, iov_ptr: usize, iovcnt: usize, offset: i64) -> AxResult<isize> {
    if offset < 0 {
        return Err(AxError::InvalidInput);
    }
    write_file_vectors(positioned_fd_entry(fd)?, iov_ptr, iovcnt, offset, false)
}

fn sys_pwritev2(fd: usize, iov_ptr: usize, iovcnt: usize, offset: i64, flags: u32) -> AxResult<isize> {
    const RWF_APPEND: u32 = 0x10;
    if flags & !RWF_APPEND != 0 {
        return Err(AxError::OperationNotSupported);
    }
    if offset < -1 {
        return Err(AxError::InvalidInput);
    }
    if flags == 0 && offset == -1 {
        return sys_writev(fd, iov_ptr, iovcnt);
    }
    write_file_vectors(positioned_fd_entry(fd)?, iov_ptr, iovcnt, offset, flags & RWF_APPEND != 0)
}

fn write_file_vectors(
    entry: process::FdEntry,
    iov_ptr: usize,
    iovcnt: usize,
    offset: i64,
    append: bool,
) -> AxResult<isize> {
    match entry.kind {
        FdKind::File | FdKind::Block(_) if entry.flags & (O_WRONLY | O_RDWR) == 0 => {
            return Err(AxError::BadFileDescriptor);
        }
        FdKind::File | FdKind::Block(_) => {}
        FdKind::Dir => return Err(AxError::BadFileDescriptor),
        _ => return Err(linux_err(LinuxError::ESPIPE)),
    }
    require_file_write(&entry)?;
    let (iovecs, count) = positioned_iovecs(iov_ptr, iovcnt, offset.max(0))?;
    if count == 0 {
        return Ok(0);
    }
    if matches!(entry.kind, FdKind::File) {
        return write_regular(&entry, &iovecs, count, (offset >= 0).then_some(offset as u64), append);
    }
    let data = gather_vector_data(&iovecs, count)?;
    let mut cursor = (offset == -1).then(|| entry.offset.lock());
    let start = cursor.as_deref().copied().unwrap_or(offset as u64);
    let FdKind::Block(node) = entry.kind else { return Err(AxError::BadFileDescriptor); };
    let n = node.write_at(start, &data)?;
    if let Some(cursor) = &mut cursor { **cursor += n as u64; }
    Ok(n as isize)
}

/// Copy only the usable user prefix. Recheck against the final offset under the
/// inode lock so concurrent appenders and aliases obey the same size boundary.
fn write_regular(entry: &process::FdEntry, iovecs: &[(usize, usize)], count: usize,
                 explicit: Option<u64>, force_append: bool) -> AxResult<isize> {
    with_file_size_limit(|limit| {
        let append = force_append || entry.flags & O_APPEND != 0;
        let count = if limit.bytes == u64::MAX || crate::procfs::is_writable_sysctl(&entry.path) {
            count
        } else {
            let start = if append { entry.file_metadata().ok_or(AxError::NotFound)?.size }
                else { explicit.unwrap_or_else(|| *entry.offset.lock()) };
            limit.allowed(start, count)?
        };
        if count == 0 { return Ok(0); }
        // Small regular writes can gather into a task-local buffer. Keep the
        // copy ahead of the offset lock, just like the allocating path.
        #[cfg(target_arch = "riscv64")]
        let mut inline;
        #[cfg(target_arch = "riscv64")]
        let allocated;
        #[cfg(target_arch = "riscv64")]
        let data = if count <= PAGE_SIZE_4K {
            inline = [0u8; PAGE_SIZE_4K];
            let copied = gather_vector_into(iovecs, &mut inline[..count])?;
            &inline[..copied]
        } else {
            allocated = gather_vector_data(iovecs, count)?;
            allocated.as_slice()
        };
        #[cfg(not(target_arch = "riscv64"))]
        let allocated = gather_vector_data(iovecs, count)?;
        #[cfg(not(target_arch = "riscv64"))]
        let data = allocated.as_slice();
        let mut cursor = explicit.is_none().then(|| entry.offset.lock());
        let position = if append { None } else { explicit.or_else(|| cursor.as_deref().copied()) };
        if position.is_some_and(|start| start > (i64::MAX as u64).saturating_sub(data.len() as u64)) {
            return Err(AxError::InvalidInput);
        }
        let (n, end) = entry.write_file_limited(position, data, limit)?;
        if let Some(cursor) = &mut cursor { **cursor = end; }
        Ok(n as isize)
    })
}

fn gather_vector_data(iovecs: &[(usize, usize)], count: usize) -> AxResult<Vec<u8>> {
    let mut data = Vec::new();
    data.try_reserve_exact(count)
        .map_err(|_| AxError::NoMemory)?;
    data.resize(count, 0);
    let copied = gather_vector_into(iovecs, &mut data)?;
    data.truncate(copied);
    Ok(data)
}

fn gather_vector_into(iovecs: &[(usize, usize)], data: &mut [u8]) -> AxResult<usize> {
    let pcb = current_pcb();
    let guard = pcb.lock();
    let mut aspace = guard.aspace.lock();
    copy_positioned_iovecs(iovecs, data.len(), |address, bytes| {
        crate::uaccess::check_user_range(address, bytes.len())?;
        let start = VirtAddr::from_usize(address);
        prepare_user_buffer(&mut aspace, start, bytes.len(), MappingFlags::READ)?;
        aspace
            .read(start, &mut data[bytes])
            .map_err(|_| AxError::BadAddress)
    })
}

fn scatter_iovecs(iovecs: &[(usize, usize)], data: &[u8]) -> AxResult<usize> {
    let pcb = current_pcb();
    let guard = pcb.lock();
    let mut written = 0;
    for &(base, len) in iovecs {
        if written == data.len() {
            break;
        }
        let copied = len.min(data.len() - written);
        if copied == 0 {
            continue;
        }
        if let Err(error) = write_user_bytes(&guard, base, &data[written..written + copied]) {
            return if written == 0 { Err(error) } else { Ok(written) };
        }
        written += copied;
    }
    Ok(written)
}

// The largest IPv4 UDP payload excludes the minimum IP and UDP headers.
const MAX_IPV4_UDP_PAYLOAD: usize = 65_507;

fn socket_iovec_buffer(size: usize) -> AxResult<Vec<u8>> {
    let mut buffer = Vec::new();
    buffer.try_reserve_exact(size).map_err(|_| AxError::NoMemory)?;
    buffer.resize(size, 0);
    Ok(buffer)
}

fn sys_readv(fd: usize, iov_ptr: usize, iovcnt: usize) -> AxResult<isize> {
    let (stdin_flags, socket) = match fd_entry_of(fd) {
        Ok(entry) if entry.flags & process::O_PATH != 0 => return Err(AxError::BadFileDescriptor),
        Ok(entry) => match entry.kind {
            FdKind::File | FdKind::Block(_) => return read_file_vectors(entry, iov_ptr, iovcnt, -1),
            FdKind::PipeRead(pipe) | FdKind::PipeReadWrite(pipe) | FdKind::SocketPair { rx: pipe, .. } => {
                let (iovecs, count) = positioned_iovecs(iov_ptr, iovcnt, 0)?;
                let data = read_buffered_stream(&pipe, entry.flags, count)?;
                return Ok(scatter_iovecs(&iovecs, &data)? as isize);
            }
            kind if matches!(kind, FdKind::Stdin)
                || matches!(&kind, FdKind::Char(node) if node.driver.is_tty()) => {
                check_stdin_read_access(entry.flags)?;
                (Some(entry.flags), None)
            }
            _ => (None, None),
        },
        Err(_) => (None, Some(crate::net::Socket::from_fd(fd)?)),
    };
    if iovcnt == 0 {
        return Ok(0);
    }
    let iovecs = read_iovecs(iov_ptr, iovcnt)?;
    if let Some(flags) = stdin_flags {
        let mut buffer = [0; CONSOLE_READ_LIMIT];
        let limit = iovecs
            .iter()
            .fold(0usize, |total, &(_, len)| total.saturating_add(len))
            .min(buffer.len());
        let received = read_console_input(flags, &mut buffer[..limit])?;
        if received == 0 {
            return Ok(0);
        }
        return Ok(scatter_iovecs(&iovecs, &buffer[..received])? as isize);
    }
    if let Some(socket) = socket {
        let limit = match socket.as_ref() {
            crate::net::Socket::Tcp(_) => crate::net::SOCKET_BUFFER_CAPACITY,
            crate::net::Socket::Udp(_) => MAX_IPV4_UDP_PAYLOAD,
        };
        let capacity = iovecs.iter()
            .fold(0usize, |sum, &(_, len)| sum.saturating_add(len))
            .min(limit);
        if capacity == 0 {
            return Ok(0);
        }
        let mut buffer = socket_iovec_buffer(capacity)?;
        let received = socket.recv(&mut buffer)?;
        return Ok(scatter_iovecs(&iovecs, &buffer[..received])? as isize);
    }

    let mut total = 0usize;
    for (base, len) in iovecs {
        if len == 0 {
            continue;
        }
        let n = match sys_read(fd, base, len) {
            Ok(n) => n,
            Err(_) if total != 0 => break,
            Err(error) => return Err(error),
        };
        total += n as usize;
        if (n as usize) < len {
            break;
        }
    }
    Ok(total as isize)
}

/// sys_write: Write to a file descriptor.
fn sys_write(fd: usize, buf_ptr: usize, count: usize) -> AxResult<isize> {
    let count = crate::uaccess::clamp_rw_count(count);
    let entry = match fd_entry_of(fd) {
        Ok(entry) if matches!(entry.kind, FdKind::Epoll(_)) => return Err(AxError::InvalidInput),
        Ok(entry) if matches!(entry.kind, FdKind::EventFd(_)) && count < 8 => return Err(AxError::InvalidInput),
        #[cfg(target_arch = "riscv64")]
        Ok(entry) if entry.open_status.cpu_latency.is_some() => entry,
        Ok(entry) if count == 0 && matches!(&entry.kind, FdKind::SocketPair { tx, .. } if tx.datagrams.is_some()) => entry,
        _ if count == 0 => return Ok(0),
        Ok(entry) => entry,
        Err(AxError::BadFileDescriptor) => return crate::net::sys_send(fd, buf_ptr, count, 0),
        Err(error) => return Err(error),
    };
    if entry.flags & process::O_PATH != 0 { return Err(AxError::BadFileDescriptor); }
    #[cfg(target_arch = "riscv64")]
    if let Some(request) = &entry.open_status.cpu_latency {
        return write_cpu_latency(entry.flags, request, buf_ptr, count);
    }
    if let FdKind::SocketPair { tx, .. } = &entry.kind {
        if let Some(messages) = &tx.datagrams { messages.check_send_len(tx.capacity(), count)?; }
    }
    if matches!(entry.kind, FdKind::File) {
        if entry.flags & (O_WRONLY | O_RDWR) == 0 { return Err(AxError::BadFileDescriptor); }
        require_file_write(&entry)?;
        return write_regular(&entry, &[(buf_ptr, count)], count, None, false);
    }
    let pcb = current_pcb();
    let pcb_guard = pcb.lock();
    // eventfd, like Linux 5.x, consumes just the first native-endian u64.
    let count = if matches!(entry.kind, FdKind::EventFd(_)) { 8 } else { count };
    let buf = read_user_vec(&pcb_guard, buf_ptr, count)?;


    match entry.kind {
        FdKind::Stdout | FdKind::StdErr => {
            if pcb_guard.capture_output {
                let mut output_buf = pcb_guard.output_buf.lock();
                let remaining = process::OUTPUT_BUF_SIZE.saturating_sub(output_buf.len());
                let write_len = buf.len().min(remaining);
                output_buf.extend_from_slice(&buf[..write_len]);
            } else {
                axhal::console::write_bytes(&buf);
            }
            Ok(buf.len() as isize)
        }
        FdKind::PipeWrite(pipe) | FdKind::PipeReadWrite(pipe) => {
            drop(pcb_guard);
            write_buffered_stream(&pipe, entry.flags, &buf)
        }
        FdKind::SocketPair { tx, .. } => {
            drop(pcb_guard);
            write_buffered_stream(&tx, entry.flags, &buf)
        }
        FdKind::File => unreachable!(),
        FdKind::Dir => Err(AxError::IsADirectory),
        // 阶段 8：字符设备的写路径（null/zero 丢弃、full 返回 ENOSPC、
        // tty/console 输出到串口）。
        FdKind::Char(node) => {
            if entry.flags & O_WRONLY as u32 == 0 && entry.flags & O_RDWR as u32 == 0 {
                return Err(AxError::BadFileDescriptor);
            }
            let n = node.driver.write(&buf)?;
            Ok(n as isize)
        }
        FdKind::Block(node) => {
            if entry.flags & (O_WRONLY | O_RDWR) == 0 { return Err(AxError::BadFileDescriptor); }
            drop(pcb_guard);
            let mut cursor = entry.offset.lock();
            let n = node.write_at(*cursor, &buf)?;
            *cursor += n as u64;
            Ok(n as isize)
        }
        FdKind::EventFd(ref event) => {
            drop(pcb_guard);
            let value = u64::from_ne_bytes(buf[..8].try_into().unwrap());
            if value == u64::MAX { return Err(AxError::InvalidInput); }
            loop {
                let observed = event.write_generation.load(Ordering::Acquire);
                if event.try_write(value) { return Ok(8); }
                if entry.effective_flags() & process::O_NONBLOCK != 0 { return Err(AxError::WouldBlock); }
                wait_for_io(&event.wait, &event.write_generation, observed)?;
            }
        }
        FdKind::TimerFd(_) | FdKind::SignalFd(_) | FdKind::Epoll(_) => {
            Err(linux_err(LinuxError::EINVAL))
        }
        FdKind::Stdin | FdKind::PipeRead(_) | FdKind::SpecialPath => Err(AxError::BadFileDescriptor),
    }
}

fn sys_pwrite64(fd: usize, buf_ptr: usize, count: usize, offset: i64) -> AxResult<isize> {
    if offset < 0 {
        return Err(AxError::InvalidInput);
    }
    let entry = positioned_fd_entry(fd)?;
    #[cfg(target_arch = "riscv64")]
    if let Some(request) = &entry.open_status.cpu_latency {
        let count = cpu_latency_positioned_count(offset, count)?;
        return write_cpu_latency(entry.flags, request, buf_ptr, count);
    }
    let count = crate::uaccess::clamp_rw_count(count);
    match entry.kind {
        FdKind::File | FdKind::Block(_) => {}
        FdKind::PipeWrite(_) | FdKind::PipeReadWrite(_) | FdKind::SocketPair { .. } => {
            return Err(linux_err(LinuxError::ESPIPE));
        }
        _ => return Err(AxError::BadFileDescriptor),
    }
    require_file_write(&entry)?;
    if entry.flags & (O_WRONLY | O_RDWR) == 0 {
        return Err(AxError::BadFileDescriptor);
    }
    if let FdKind::Block(node) = entry.kind {
        let data = read_user_vec(&current_pcb().lock(), buf_ptr, count)?;
        return Ok(node.write_at(offset as u64, &data)? as isize);
    }
    write_regular(&entry, &[(buf_ptr, count)], count, Some(offset as u64), false)
}

fn sys_writev(fd: usize, iov_ptr: usize, iovcnt: usize) -> AxResult<isize> {
    let socket = match fd_entry_of(fd) {
        Ok(entry) if matches!(entry.kind, FdKind::File | FdKind::Block(_)) => {
            return write_file_vectors(entry, iov_ptr, iovcnt, -1, false);
        }
        Ok(process::FdEntry { kind: FdKind::PipeWrite(pipe) | FdKind::PipeReadWrite(pipe) | FdKind::SocketPair { tx: pipe, .. }, flags, .. }) => {
            let (iovecs, count) = positioned_iovecs(iov_ptr, iovcnt, 0)?;
            return write_buffered_stream(&pipe, flags, &gather_vector_data(&iovecs, count)?);
        }
        Ok(_) => None,
        Err(_) => Some(crate::net::Socket::from_fd(fd)?),
    };
    if iovcnt == 0 {
        return Ok(0);
    }
    let iovecs = read_iovecs(iov_ptr, iovcnt)?;
    if let Some(socket) = socket {
        let count = match socket.as_ref() {
            crate::net::Socket::Tcp(_) => iovecs.iter()
                .fold(0usize, |sum, &(_, len)| sum.saturating_add(len))
                .min(crate::net::SOCKET_BUFFER_CAPACITY),
            crate::net::Socket::Udp(_) => iovecs.iter()
                .try_fold(0usize, |sum, &(_, len)| sum.checked_add(len))
                .filter(|&size| size <= MAX_IPV4_UDP_PAYLOAD)
                .ok_or_else(|| linux_err(LinuxError::EMSGSIZE))?,
        };
        if count == 0 {
            return Ok(0);
        }
        let data = gather_vector_data(&iovecs, count)?;
        if matches!(socket.as_ref(), crate::net::Socket::Udp(_)) && data.len() != count {
            return Err(AxError::BadAddress);
        }
        return Ok(socket.send(&data)? as isize);
    }
    let mut total = 0usize;
    for (base, len) in iovecs {
        if len == 0 {
            continue;
        }
        let n = match sys_write(fd, base, len) {
            Ok(n) => n,
            Err(_) if total != 0 => break,
            Err(error) => return Err(error),
        };
        total += n as usize;
        if (n as usize) < len {
            break;
        }
    }
    Ok(total as isize)
}

/// Resolve path names using the directory descriptor's backing filesystem.
fn resolve_at(dirfd: usize, path: &str) -> AxResult<memfs::ResolvedPath> {
    resolve_at_with(dirfd, path, true)
}

fn resolve_at_nofollow(dirfd: usize, path: &str) -> AxResult<memfs::ResolvedPath> {
    resolve_at_with(dirfd, path, false)
}

fn resolve_at_with(dirfd: usize, path: &str, follow_final: bool) -> AxResult<memfs::ResolvedPath> {
    resolve_at_as(dirfd, path, follow_final, None)
}

fn resolve_at_as(dirfd: usize, path: &str, follow_final: bool, as_cred: Option<crate::cred::Cred>) -> AxResult<memfs::ResolvedPath> {
    if path.split('/').any(|name| name.len() > 255) {
        return Err(linux_err(LinuxError::ENAMETOOLONG));
    }
    if path.is_empty() {
        return Err(AxError::NotFound);
    }
    let pcb = current_pcb();
    let guard = pcb.lock();
    let context = guard.fs_context.lock().clone();
    let root = context.root.resolved()?;
    let base = if path.starts_with('/') {
        root.clone()
    } else if dirfd as i32 as isize == AT_FDCWD {
        context.cwd.resolved()?
    } else {
        let fds = guard.fd_table.lock();
        let entry = fds.get(dirfd).ok_or(AxError::BadFileDescriptor)?;
        memfs::DirectoryRef::from_fd(entry)?.resolved()?
    };
    let cred = as_cred.unwrap_or_else(|| guard.model.cred.clone());
    drop(guard);
    memfs::resolve_from(&root, &base, path, follow_final, |fs, name| {
        if name.starts_with("/proc/") || name.starts_with("/sys/") {
            let guard = pcb.lock();
            if let Some(entry) = crate::procfs::lookup(&guard, name) {
                return if entry.is_dir { Ok(()) } else { Err(AxError::NotADirectory) };
            }
            if crate::procfs::entries(&guard, name).is_some() { return Ok(()); }
        }
        let dir = fs.metadata(name).ok_or(AxError::NotFound)?;
        if !dir.is_dir { return Err(AxError::NotADirectory); }
        if !dir.allows(&cred, 1) { return Err(AxError::PermissionDenied); }
        Ok(())
    })
}

/// An opening FIFO counts as a prospective endpoint. Remembering the peer's
/// open sequence permits a rendezvous even if the peer closes immediately.
fn open_named_pipe(pipe: Arc<process::MemPipe>, flags: u32) -> AxResult<FdKind> {
    let mode = flags & 3;
    if mode == 3 { return Err(AxError::InvalidInput); }
    let writer = mode == O_WRONLY;
    let nonblock = flags & process::O_NONBLOCK != 0;
    let (peers, opens) = if writer {
        (&pipe.readers, &pipe.reader_opens)
    } else {
        (&pipe.writers, &pipe.writer_opens)
    };
    let observed = opens.load(Ordering::Acquire);
    let had_peer = peers.load(Ordering::Acquire) != 0;
    if writer && nonblock && !had_peer {
        return Err(linux_err(LinuxError::ENXIO));
    }
    if mode != O_WRONLY {
        pipe.readers.fetch_add(1, Ordering::AcqRel);
        pipe.reader_opens.fetch_add(1, Ordering::Release);
        pipe.notify_writers();
    }
    if mode != O_RDONLY {
        pipe.writers.fetch_add(1, Ordering::AcqRel);
        pipe.writer_opens.fetch_add(1, Ordering::Release);
        pipe.notify_readers();
    }
    let kind = match mode {
        O_RDONLY => FdKind::PipeRead(pipe.clone()),
        O_WRONLY => FdKind::PipeWrite(pipe.clone()),
        _ => FdKind::PipeReadWrite(pipe.clone()),
    };
    if !nonblock && mode != O_RDWR && !had_peer {
        let (queue, generation) = if writer { (&pipe.write_wait, &pipe.write_generation) }
            else { (pipe.read_wait.as_ref(), &pipe.read_generation) };
        loop {
            let sequence = generation.load(Ordering::Acquire);
            if peers.load(Ordering::Acquire) != 0 || opens.load(Ordering::Acquire) != observed {
                break;
            }
            if let Err(err) = wait_for_io(queue, generation, sequence) {
                kind.release_endpoint();
                return Err(err);
            }
        }
    }
    Ok(kind)
}

#[cfg(target_arch = "riscv64")]
fn check_cpu_latency_open(
    node: &crate::drivers::chardev::CharNode,
    flags: u32,
    cred: &crate::cred::Cred,
) -> AxResult<()> {
    use crate::drivers::cpu_latency;
    if !cpu_latency::is_node(node) {
        return Ok(());
    }
    if flags & O_DIRECTORY != 0 {
        return Err(AxError::NotADirectory);
    }
    if flags & process::O_PATH == 0 {
        let access = match flags & 3 {
            O_RDONLY => 4,
            O_WRONLY => 2,
            O_RDWR => 6,
            _ => return Err(AxError::InvalidInput),
        };
        if !cred.allows_mode(cpu_latency::MODE, 0, 0, access) {
            return Err(AxError::PermissionDenied);
        }
    }
    Ok(())
}

fn open_special_node(node: &memfs::SpecialNode, flags: u32, cred: crate::cred::Cred) -> AxResult<FdKind> {
    if flags & process::O_PATH != 0 { return Ok(FdKind::SpecialPath); }
    let meta = node.metadata();
    let access = match flags & 3 { O_RDONLY => 4, O_WRONLY => 2, O_RDWR => 6, _ => return Err(AxError::InvalidInput) };
    if !meta.allows(&cred, access) { return Err(AxError::PermissionDenied); }
    // Linux dev_t uses 12 major bits and 20 minor bits in the syscall argument.
    let major = (node.device >> 8) & 0xfff;
    let minor = (node.device & 0xff) | ((node.device >> 12) & 0xfff00);
    match meta.mode & 0o170000 {
        S_IFIFO => open_named_pipe(node.pipe(cred.uid, cred.is_root()), flags),
        S_IFCHR => {
            let node = crate::drivers::chardev::lookup_dev(major, minor)
                .ok_or_else(|| linux_err(LinuxError::ENXIO))?;
            #[cfg(target_arch = "riscv64")]
            check_cpu_latency_open(node, flags, &cred)?;
            Ok(FdKind::Char(node))
        }
        S_IFBLK => crate::drivers::blockdev::nodes().find(|n| n.major == major && n.minor == minor)
            .map(FdKind::Block).ok_or_else(|| linux_err(LinuxError::ENXIO)),
        _ => Err(AxError::InvalidInput),
    }
}

fn sys_memfd_create(name: usize, flags: u32) -> AxResult<isize> {
    const CLOEXEC: u32 = 1;
    const ALLOW_SEALING: u32 = 2;
    const HUGETLB: u32 = 4;
    let valid = CLOEXEC | ALLOW_SEALING | HUGETLB | if flags & HUGETLB != 0 { 0x3f << 26 } else { 0 };
    if flags & !valid != 0 { return Err(AxError::InvalidInput); }
    let pcb = current_pcb();
    let task = pcb.lock();
    let name = crate::uaccess::read_c_bytes(&task.aspace.lock(), name, 250)
        .map_err(|e| if e == linux_err(LinuxError::ENAMETOOLONG) { AxError::InvalidInput } else { e })?;
    if flags & HUGETLB != 0 { return Err(linux_err(LinuxError::ENODEV)); }
    let file = memfs::FileHandle::memfd(name, flags & ALLOW_SEALING != 0, &task.model.cred);
    drop(task);
    open_memfd(file, O_RDWR | if flags & CLOEXEC != 0 { O_CLOEXEC } else { 0 })
}

fn open_memfd(file: memfs::FileHandle, flags: u32) -> AxResult<isize> {
    if flags & O_DIRECTORY != 0 { return Err(AxError::NotADirectory); }
    let pcb = current_pcb();
    let fs = memfs::FileSystem::anonymous_shmem();
    let name = file.memfd_name().ok_or(AxError::InvalidInput)?;
    let path = alloc::format!("/memfd:{} (deleted)", String::from_utf8_lossy(&name));
    let path_only = flags & process::O_PATH != 0;
    let mode = match flags & 3 { O_RDONLY => 4, O_WRONLY => 2, O_RDWR => 6, _ => return Err(AxError::InvalidInput) };
    let access = if path_only { None } else {
        let cred = pcb.lock().model.cred.clone();
        if !file.metadata().allows(&cred, mode) { return Err(AxError::PermissionDenied); }
        let writable = mode & 2 != 0;
        let usage = if writable { memfs::FileUse::Write } else { memfs::FileUse::Read };
        if flags & O_TRUNC != 0 && !file.metadata().allows(&cred, 2) { return Err(AxError::PermissionDenied); }
        Some(file.acquire(usage, flags & process::O_NONBLOCK != 0)?)
    };
    let task = pcb.lock();
    let mut table = task.fd_table.lock();
    let limit = task.nofile_limit();
    if !path_only && flags & O_TRUNC != 0 {
        // A full shared descriptor table must not truncate an existing inode.
        table.free_fd_at_least(0, limit).ok_or(AxError::TooManyOpenFiles)?;
        file.truncate_checked(0, |_| Ok(()))?;
    }
    let fd = table.alloc_entry(limit, flags & !(O_CREAT | O_TRUNC | O_EXCL),
        path, FdKind::File).ok_or(AxError::TooManyOpenFiles)?;
    let entry = table.get_mut(fd).unwrap();
    entry.file = Some(file);
    entry.file_system = fs;
    entry.file_access = access;
    Ok(fd as isize)
}

/// sys_openat: Open a file relative to a directory fd.
fn sys_openat(dirfd: usize, path_ptr: usize, flags: usize, mode: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let path = {
        let guard = pcb.lock();
        read_user_string(&guard, path_ptr, 4096)?
    };
    const O_NOFOLLOW: u32 = 0o400000;
    let flags = flags as u32;
    let exclusive = flags & (O_CREAT | O_EXCL) == O_CREAT | O_EXCL;
    let follow = flags & O_NOFOLLOW == 0 && !exclusive;
    let memfs::ResolvedPath { name: path, file_system } = resolve_at_with(dirfd, &path, follow)?;
    let memfd = if path.starts_with("/proc/") {
        let task = pcb.lock();
        crate::procfs::fd_number(&task, &path)
            .and_then(|fd| task.fd_table.lock().get(fd)?.file.clone())
            .filter(|file| file.memfd_name().is_some())
    } else { None };
    if let Some(file) = memfd.as_ref() {
        if follow { return open_memfd(file.clone(), flags); }
    }
    let magic_target = memfd.and_then(|file| file.memfd_name())
        .map(|name| alloc::format!("/memfd:{} (deleted)", String::from_utf8_lossy(&name)));
    if let Some(target) = (!follow).then(|| magic_target.or_else(|| file_system.read_link(&path))).flatten() {
        if exclusive { return Err(AxError::AlreadyExists); }
        if flags & process::O_PATH == 0 { return Err(linux_err(LinuxError::ELOOP)); }
        if flags & O_DIRECTORY != 0 { return Err(AxError::NotADirectory); }
        let guard = pcb.lock();
        let mut table = guard.fd_table.lock();
        let fd = table.alloc_fs_entry(guard.nofile_limit(), flags, path, FdKind::File, file_system).ok_or(AxError::TooManyOpenFiles)?;
        table.get_mut(fd).unwrap().link_target = Some(Arc::from(target.as_str()));
        return Ok(fd as isize);
    }

    let kind = match path.as_str() {
        // `/dev/stdin|stdout|stderr` 不是设备节点，而是"本进程的 0/1/2"：
        // 它们要参与输出捕获（`capture_output`）与重定向，所以单独表达。
        "/dev/stdin" => Some(FdKind::Stdin),
        "/dev/stdout" => Some(FdKind::Stdout),
        "/dev/stderr" => Some(FdKind::StdErr),
        _ => None,
    };

    let pcb_guard = pcb.lock();
    let limit = pcb_guard.nofile_limit();

    // 阶段 8：`/dev/*` 特殊文件。字符设备与块设备都走各自的驱动框架，
    // 路径 → 节点的查找在 `drivers::chardev` / `drivers::blockdev` 里，
    // 新增设备只需要往节点表里加一项，不用再改这个 `match`。
    if kind.is_none() {
        if let Some(node) = crate::drivers::chardev::lookup(&path) {
            #[cfg(target_arch = "riscv64")]
            check_cpu_latency_open(node, flags, &pcb_guard.model.cred)?;
            let fd = {
                let mut fd_table = pcb_guard.fd_table.lock();
                fd_table.alloc_entry(limit, flags, path, FdKind::Char(node))
            };
            return fd.map(|f| f as isize).ok_or(AxError::TooManyOpenFiles);
        }
        if let Some(node) = crate::drivers::blockdev::lookup(&path) {
            if node.major == crate::drivers::loopdev::MAJOR && flags & process::O_PATH == 0 {
                let access = match flags & 3 { O_RDONLY => 4, O_WRONLY => 2, O_RDWR => 6, _ => return Err(AxError::InvalidInput) };
                if !pcb_guard.model.cred.allows_mode(0o660, 0, 0, access) { return Err(AxError::PermissionDenied); }
            }
            let fd = {
                let mut fd_table = pcb_guard.fd_table.lock();
                fd_table.alloc_entry(limit, flags, path, FdKind::Block(node))
            };
            return fd.map(|f| f as isize).ok_or(AxError::TooManyOpenFiles);
        }
    }

    // `/dev/*` 特殊文件：只需要 fd 表。
    if let Some(kind) = kind {
        let fd = {
            let mut fd_table = pcb_guard.fd_table.lock();
            fd_table.alloc_entry(limit, flags, path, kind)
        };
        return fd.map(|f| f as isize).ok_or(AxError::TooManyOpenFiles);
    }

    // 阶段 8: synthetic procfs. `/proc/self/...` is not a real file, so it has to
    // be recognized before the memory filesystem is asked about it. The content
    // itself is generated on `read` (see `sys_read`, `crate::procfs::content`).
    //
    // 锁序：这里**只**持有 PCB 锁。`procfs::lookup` 的参数是 `&pcb_guard`，但它
    // 在计算 `/proc/<pid>/status` 的大小时可能间接去拿 fd 表的锁（`FDSize`），
    // 所以调用它之前绝不能先锁住 fd 表 —— 那会触发 `axstd::sync::Mutex` 的
    // "同一任务重复加锁" 断言。fd 表的锁在每个分支里单独取、单独释放。
    if let Some(proc_entry) = crate::procfs::lookup(&pcb_guard, &path) {
        if flags & (O_WRONLY | O_RDWR) != 0
            && !(crate::procfs::is_writable_sysctl(&path) && pcb_guard.model.cred.is_root()) {
            return Err(AxError::PermissionDenied);
        }
        if proc_entry.is_dir {
            let fd = {
                let mut fd_table = pcb_guard.fd_table.lock();
                fd_table.alloc_entry(limit, flags, path, FdKind::Dir)
            };
            return fd.map(|f| f as isize).ok_or(AxError::TooManyOpenFiles);
        }
        if flags & O_DIRECTORY != 0 {
            return Err(AxError::NotADirectory);
        }
        let snapshot = crate::procfs::mapping_snapshot(&pcb_guard, &path)?;
        let fd = {
            let mut fd_table = pcb_guard.fd_table.lock();
            let fd = fd_table.alloc_entry(limit, flags, path, FdKind::File);
            if let Some(entry) = fd.and_then(|fd| fd_table.get_mut(fd)) {
                if crate::procfs::belongs_to_ipc(&entry.path) { entry.proc_ipc=Some(pcb_guard.ipc.clone()); }
                if crate::procfs::is_pagemap(&pcb_guard, &entry.path) {
                    entry.proc_pagemap = Some(Arc::downgrade(&pcb_guard.aspace));
                }
                entry.proc_snapshot = snapshot;
            }
            fd
        };
        return fd.map(|f| f as isize).ok_or(AxError::TooManyOpenFiles);
    }

    // Keep the slot available until install so EMFILE cannot create or truncate a file.
    let mut fd_table = pcb_guard.fd_table.lock();
    fd_table.free_fd_at_least(0, limit).ok_or(AxError::TooManyOpenFiles)?;
    let existed = file_system.exists(&path);
    if existed && flags & process::O_PATH == 0 && flags & (O_WRONLY | O_RDWR | O_TRUNC) != 0 {
        file_system.inode_flags(&path).check_write(flags & (O_APPEND | O_TRUNC) == O_APPEND)?;
    }
    if flags & (O_WRONLY | O_RDWR | O_TRUNC) != 0 || !existed && flags & O_CREAT != 0 {
        file_system.require_writable()?;
    }
    let mount_writer = if flags & (O_WRONLY | O_RDWR) != 0 && flags & process::O_PATH == 0 {
        file_system.open_writer()?
    } else {
        None
    };
    if !existed {
        if flags & O_CREAT == 0 {
            return Err(AxError::NotFound);
        }
        let parent = match path.rfind('/') {
            Some(0) | None => "/",
            Some(i) => &path[..i],
        };
        if !file_system.is_dir(parent) {
            return Err(AxError::NotFound);
        }
        let mode = mode & !pcb_guard.fs_context.lock().umask;
        file_system.create_user_node(&path, memfs::CreateKind::Regular, flags & O_EXCL != 0, mode as u32, pcb_guard.model.cred.clone())?;
    } else if flags & O_CREAT != 0 && flags & O_EXCL != 0 {
        return Err(AxError::AlreadyExists);
    }

    let meta = file_system.metadata(&path).ok_or(AxError::NotFound)?;
    if existed && flags & process::O_PATH == 0 {
        const O_NOATIME: u32 = 0o1000000;
        let uid = pcb_guard.model.cred.fsuid;
        if flags & O_NOATIME != 0 && uid != 0 && uid != meta.uid {
            return Err(linux_err(LinuxError::EPERM));
        }
        let access = match flags & 3 { 0 => 4, 1 => 2, _ => 6 };
        if !meta.allows(&pcb_guard.model.cred, access) { return Err(AxError::PermissionDenied); }
    }
    if meta.is_dir {
        if flags & (O_WRONLY | O_RDWR | O_CREAT) != 0 && flags & process::O_PATH == 0 {
            return Err(AxError::IsADirectory);
        }
        let disk_dir = file_system.pin_ext2(&path);
        let fd = fd_table
            .alloc_fs_entry(limit, flags, path, FdKind::Dir, file_system)
            .ok_or(AxError::TooManyOpenFiles)?;
        fd_table.get_mut(fd).unwrap().file = disk_dir;
        return Ok(fd as isize);
    }
    if flags & O_DIRECTORY != 0 {
        return Err(AxError::NotADirectory);
    }
    if let Some(node) = file_system.special_node(&path) {
        let cred = pcb_guard.model.cred.clone();
        drop(fd_table);
        drop(pcb_guard);
        let kind = open_special_node(&node, flags, cred)?;
        let guard = pcb.lock();
        let mut table = guard.fd_table.lock();
        let Some(fd) = table.alloc_fs_entry(guard.nofile_limit(), flags, path, kind.clone(), file_system) else {
            kind.release_endpoint();
            return Err(AxError::TooManyOpenFiles);
        };
        table.get_mut(fd).unwrap().special = Some(node);
        return Ok(fd as isize);
    }
    let file = file_system.open_file(&path);
    let fat_file = if let Some((volume, relative)) = file_system.vfat_path(&path) {
        Some(volume.pin(&file_system, relative).ok_or(AxError::NotFound)?)
    } else { None };
    let writable = flags & process::O_PATH == 0 && flags & (O_WRONLY | O_RDWR) != 0;
    let truncate = flags & process::O_PATH == 0 && flags & O_TRUNC != 0;
    // A lease holder can share this table and must be able to release its
    // lease while we sleep. The resolved inode stays pinned across the wait.
    drop(fd_table);
    drop(pcb_guard);
    let nonblocking = flags & process::O_NONBLOCK != 0;
    let mut access = match &file {
        Some(inode) if flags & process::O_PATH == 0 => {
            let usage = if writable || truncate { memfs::FileUse::Write } else { memfs::FileUse::Read };
            Some(inode.acquire(usage, nonblocking)?)
        }
        _ => None,
    };
    if truncate {
        if let Some(fat) = &fat_file { fat.truncate(0, |_| Ok(()))?; }
        else { file_system.truncate_checked(&path, file.as_ref(), 0, |_| Ok(()))?; }
        if !writable {
            if let Some(inode) = &file { access = Some(inode.acquire(memfs::FileUse::Read, nonblocking)?); }
        }
    }

    let pcb_guard = pcb.lock();
    let limit = pcb_guard.nofile_limit();
    let mut fd_table = pcb_guard.fd_table.lock();
    let fd = fd_table.alloc_entry(limit, flags, path, FdKind::File).ok_or(AxError::TooManyOpenFiles)?;
    if let Some(entry) = fd_table.get_mut(fd) {
        entry.file = file;
        entry.fat_file = fat_file;
        entry.file_system = file_system;
        entry.mount_writer = mount_writer;
        entry.file_access = access;
        if flags & O_APPEND != 0 {
            *entry.offset.lock() = meta.size;
        }
    }
    Ok(fd as isize)
}

/// sys_close: Close a file descriptor.
fn sys_close(fd: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let pcb_guard = pcb.lock();
    pcb_guard.fd_table.lock().close(fd)?;
    Ok(0)
}

fn sys_close_range(first: u32, last: u32, flags: u32) -> AxResult<isize> {
    const UNSHARE: u32 = 1 << 1;
    const CLOEXEC: u32 = 1 << 2;
    if first > last || flags & !(UNSHARE | CLOEXEC) != 0 { return Err(AxError::InvalidInput); }

    let pcb = current_pcb();
    let mut task = pcb.lock();
    if flags & UNSHARE != 0 { task.unshare_files(); }
    let mut files = task.fd_table.lock();
    // Bound work by the allocated table, including FDs above a lowered rlimit.
    let end = files.capacity().min((last as usize).saturating_add(1));
    for fd in first as usize..end {
        if flags & CLOEXEC != 0 {
            let _ = files.set_cloexec(fd, true);
        } else {
            let _ = files.close(fd);
        }
    }
    Ok(0)
}

/// sys_dup: Duplicate a file descriptor to the lowest free number.
///
/// 阶段 7：sockets are duplicated too, and -- per POSIX -- the new descriptor
/// does **not** inherit `FD_CLOEXEC`. The target number is picked before the
/// duplication so a failure leaves no half-created descriptor behind.
fn sys_dup(old_fd: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let pcb_guard = pcb.lock();
    let mut fd_table = pcb_guard.fd_table.lock();
    fd_table.fd_flags(old_fd)?;
    let limit = pcb_guard.nofile_limit();
    let new_fd = fd_table.free_fd_at_least(0, limit).ok_or(AxError::TooManyOpenFiles)?;
    fd_table.dup2(limit, old_fd, new_fd, false)?;
    Ok(new_fd as isize)
}

/// sys_dup3: Duplicate a file descriptor to a specific target.
///
/// 阶段 7：`flags` may only contain `O_CLOEXEC` (which then applies to the new
/// descriptor). Unlike `dup2()`, `old_fd == new_fd` is an error here -- Linux
/// returns `EINVAL`, which is also why glibc's `dup2()` special-cases the
/// identical-descriptor call and only uses this syscall for the real work.
fn sys_dup3(old_fd: usize, new_fd: usize, flags: usize) -> AxResult<isize> {
    if old_fd == new_fd || flags & !(O_CLOEXEC as usize) != 0 {
        return Err(AxError::InvalidInput);
    }
    let pcb = current_pcb();
    let pcb_guard = pcb.lock();
    pcb_guard
        .fd_table
        .lock()
        .dup2(pcb_guard.nofile_limit(), old_fd, new_fd, flags & O_CLOEXEC as usize != 0)?;
    Ok(new_fd as isize)
}

/// sys_fcntl: descriptor flags (`FD_CLOEXEC`) and status flags.
///
/// 阶段 7：this is the other half of `CLOEXEC`. A program can create a
/// close-on-exec descriptor with `O_CLOEXEC`/`SOCK_CLOEXEC`, but glibc's
/// `fopen(..., "e")`, `posix_spawn()` file actions and busybox's shell
/// redirections all reach for `fcntl(F_SETFD, FD_CLOEXEC)` instead, on a
/// descriptor that was opened without the flag.
///
/// Supported commands:
/// * `F_DUPFD` / `F_DUPFD_CLOEXEC` -- duplicate to the lowest fd `>= arg`, with
///   `FD_CLOEXEC` copied (`dup2()` semantics) or set;
/// * `F_GETFD` / `F_SETFD` -- read/write `FD_CLOEXEC` (only bit 0 exists here);
/// * `F_GETFL` / `F_SETFL` -- read the open flags, change `O_APPEND` /
///   `O_NONBLOCK`; every other bit is read-only after `open()` and ignored,
///   like Linux does.
///
/// Record locks apply to byte ranges on the underlying inode.
fn sys_fcntl(fd: usize, cmd: usize, arg: usize) -> AxResult<isize> {
    const F_DUPFD: usize = 0;
    const F_GETFD: usize = 1;
    const F_SETFD: usize = 2;
    const F_GETFL: usize = 3;
    const F_SETFL: usize = 4;
    const F_DUPFD_CLOEXEC: usize = 1030;
    const F_SETPIPE_SZ: usize = 1031;
    const F_GETPIPE_SZ: usize = 1032;
    const FD_CLOEXEC: u32 = 1;

    const ADD_SEALS: usize = 1033;
    const GET_SEALS: usize = 1034;
    if matches!(cmd, ADD_SEALS | GET_SEALS) {
        let pcb = current_pcb();
        let task = pcb.lock();
        let table = task.fd_table.lock();
        if table.get_socket(fd).is_some() { return Err(AxError::InvalidInput); }
        let entry = table.get(fd).ok_or(AxError::BadFileDescriptor)?;
        if entry.flags & process::O_PATH != 0 { return Err(AxError::BadFileDescriptor); }
        if cmd == ADD_SEALS && entry.flags & (O_WRONLY | O_RDWR) == 0 { return Err(linux_err(LinuxError::EPERM)); }
        let file = entry.file.as_ref().ok_or(AxError::InvalidInput)?;
        if cmd == GET_SEALS { return Ok(file.seals(entry.file_system.is_tmpfs())? as isize); }
        file.add_seals(arg as u32, entry.file_system.is_tmpfs())?;
        return Ok(0);
    }
    if matches!(cmd, crate::file_leases::SET | crate::file_leases::GET | crate::file_leases::SETSIG | crate::file_leases::GETSIG) {
        let entry = fd_entry_of(fd)?;
        if entry.flags & process::O_PATH != 0 { return Err(AxError::BadFileDescriptor); }
        let Some(access) = entry.file_access else {
            return if cmd == crate::file_leases::GET { Ok(crate::file_leases::UNLOCK as isize) }
                else { Err(AxError::InvalidInput) };
        };
        let pcb = current_pcb();
        let guard = pcb.lock();
        return access.lease_command(cmd, arg, fd, guard.tgid, guard.model.cred.fsuid);
    }
    if matches!(cmd, crate::record_locks::GET | crate::record_locks::SET | crate::record_locks::SET_WAIT) {
        return crate::record_locks::fcntl(fd, cmd, arg);
    }

    let pcb = current_pcb();
    let pcb_guard = pcb.lock();
    let mut fd_table = pcb_guard.fd_table.lock();
    match cmd {
        F_SETPIPE_SZ | F_GETPIPE_SZ => {
            let entry = fd_table.get(fd).ok_or(AxError::BadFileDescriptor)?;
            let pipe = match &entry.kind {
                FdKind::PipeRead(pipe) | FdKind::PipeWrite(pipe) | FdKind::PipeReadWrite(pipe) => pipe.clone(),
                _ => return Err(AxError::BadFileDescriptor),
            };
            let privileged = pcb_guard.model.cred.is_root();
            drop(fd_table);
            drop(pcb_guard);
            if cmd == F_GETPIPE_SZ {
                return Ok(pipe.capacity() as isize);
            }
            Ok(pipe.resize(arg as u32, privileged)? as isize)
        }
        F_DUPFD | F_DUPFD_CLOEXEC => {
            // Linux reports `EINVAL` (not `ENOMEM`) when `arg` is beyond the open
            // file limit.
            fd_table.fd_flags(fd)?;
            let limit = pcb_guard.nofile_limit();
            if arg >= limit {
                return Err(AxError::InvalidInput);
            }
            let new_fd = fd_table.free_fd_at_least(arg, limit).ok_or(AxError::TooManyOpenFiles)?;
            fd_table.dup2(limit, fd, new_fd, cmd == F_DUPFD_CLOEXEC)?;
            Ok(new_fd as isize)
        }
        F_GETFD => {
            let flags = fd_table.fd_flags(fd)?;
            Ok(if flags & O_CLOEXEC != 0 {
                FD_CLOEXEC as isize
            } else {
                0
            })
        }
        F_SETFD => {
            fd_table.set_cloexec(fd, arg as u32 & FD_CLOEXEC != 0)?;
            Ok(0)
        }
        F_GETFL => {
            // `O_CLOEXEC` is a descriptor flag, not an open flag: it is reported
            // by `F_GETFD` only.
            let flags = fd_table.fd_flags(fd)?;
            Ok((flags & !O_CLOEXEC) as isize)
        }
        F_SETFL => {
            if let Some(entry) = fd_table.get(fd) {
                if entry.effective_flags() & O_APPEND != 0 && arg as u32 & O_APPEND == 0
                    && entry.file.as_ref().is_some_and(|file| file.flags().is_append()) {
                    return Err(linux_err(LinuxError::EPERM));
                }
            }
            let socket = fd_table.get_socket(fd).cloned();
            fd_table.set_status_flags(fd, arg as u32)?;
            // `O_NONBLOCK` on a socket is not just a descriptor flag: the
            // blocking loops live inside the socket, so the change has to be
            // pushed down. Without this, `fcntl(fd, F_SETFL, O_NONBLOCK)` on a
            // connected socket would keep blocking in `recv()`.
            //
            // The descriptor locks are released first: pushing the flag down
            // takes the socket's own lock, which a blocked `read()` may hold, and
            // that reader needs the PCB lock as soon as it returns.
            drop(fd_table);
            drop(pcb_guard);
            if let Some(sock) = socket {
                let nonblock = arg as u32 & crate::process::O_NONBLOCK != 0;
                if sock.is_nonblocking() != nonblock {
                    sock.set_nonblocking(nonblock)?;
                }
            }
            Ok(0)
        }
        _ => {
            fd_table.fd_flags(fd)?;
            Err(AxError::InvalidInput)
        }
    }
}

/// Size of `path` for `lseek(SEEK_END)`: a synthetic `/proc` file reports the
/// length of the content it would generate, everything else comes from the
/// memory/ext4 filesystem.
fn file_size(entry: &process::FdEntry) -> i64 {
    let path = &entry.path;
    let pcb = current_pcb();
    let guard = pcb.lock();
    match crate::procfs::lookup(&guard, path) {
        Some(entry) => entry.size as i64,
        None => entry.file_metadata().map(|m| m.size as i64).unwrap_or(0),
    }
}

/// sys_lseek: Seek to a position in a file.
fn sys_lseek(fd: usize, offset: i64, whence: usize) -> AxResult<isize> {
    let entry = fd_entry_of(fd)?;
    #[cfg(target_arch = "riscv64")]
    if matches!(&entry.kind, FdKind::Char(node) if crate::drivers::cpu_latency::is_node(node)) {
        if entry.flags & process::O_PATH != 0 {
            return Err(AxError::BadFileDescriptor);
        }
        const SEEK_MAX: u32 = 4;
        if whence as u32 > SEEK_MAX {
            return Err(AxError::InvalidInput);
        }
        return Ok(*entry.offset.lock() as isize);
    }
    if matches!(entry.kind, FdKind::SpecialPath) { return Err(AxError::BadFileDescriptor); }
    if matches!(entry.kind, FdKind::Epoll(_) | FdKind::PipeRead(_) | FdKind::PipeWrite(_) | FdKind::PipeReadWrite(_)) {
        return Err(linux_err(LinuxError::ESPIPE));
    }
    // 阶段 8：`/dev/vda` 的"文件大小"就是盘的容量 —— `memfs` 里没有这个
    // 路径，直接查文件系统会得到 0，`SEEK_END` 就会永远停在 0。
    let size = match entry.kind {
        FdKind::Block(node) => node.size_bytes() as i64,
        _ => file_size(&entry),
    };
    let base = match whence {
        0 => 0,
        1 => *entry.offset.lock() as i64,
        2 => size,
        _ => return Err(AxError::InvalidInput),
    };
    let new_offset = base.checked_add(offset).ok_or(AxError::InvalidInput)?;
    if new_offset < 0 {
        return Err(AxError::InvalidInput);
    }
    *entry.offset.lock() = new_offset as u64;
    Ok(new_offset as isize)
}

mod loop_ioctl;
pub(crate) mod robust;
mod splice;

/// sys_ioctl: Terminal window size and non-blocking mode are meaningful even
/// without a real tty; other requests are rejected instead of pretending.
fn sys_ioctl(fd: usize, request: usize, arg: usize) -> AxResult<isize> {
    const TIOCGWINSZ: usize = 0x5413;
    const TIOCSCTTY: usize = 0x540E;
    const TIOCGPGRP: usize = 0x540F;
    const TIOCSPGRP: usize = 0x5410;
    const FIONREAD: usize = 0x541b;
    const FIONBIO: usize = 0x5421;
    /// 阶段 8：块设备容量（`u64`，`_IOR(0x12,114,size_t)`）。
    const BLKGETSIZE64: usize = 0x8008_1272;
    /// 阶段 8：块设备逻辑块大小（`int`）。
    const BLKSSZGET: usize = 0x1268;
    if request == FIONBIO {
        let pcb = current_pcb();
        let guard = pcb.lock();
        let copied = read_user_vec(&guard, arg, core::mem::size_of::<i32>());
        // Keep validation and the update under one FD-table lock, without
        // nesting it inside the address-space lock.
        let mut fd_table = guard.fd_table.lock();
        fd_table.fd_flags(fd)?;
        let flags = i32::from_ne_bytes(copied?.try_into().unwrap());
        fd_table.set_nonblocking(fd, flags != 0)?;
        return Ok(0);
    }

    let entry = fd_entry_of(fd)?;
    // The command encodes sizeof(long), but Linux copies an int on RV64.
    if request >> 8 == 0x4c { return loop_ioctl::ioctl(&entry, request, arg); }
    const FS_IOC_GETFLAGS: usize = 0x8008_6601;
    const FS_IOC_SETFLAGS: usize = 0x4008_6602;
    if matches!(request, FS_IOC_GETFLAGS | FS_IOC_SETFLAGS) {
        if entry.flags & process::O_PATH != 0 { return Err(AxError::BadFileDescriptor); }
        let pcb = current_pcb();
        let guard = pcb.lock();
        if request == FS_IOC_GETFLAGS {
            let flags = if let Some(file) = &entry.file { file.flags() }
                else if let Some(dir) = &entry.directory_flags { dir.lock().flags }
                else { return Err(linux_err(LinuxError::ENOTTY)); };
            write_user_u32(&guard, arg, flags.0)?;
        } else {
            if entry.file.is_none() && entry.directory_flags.is_none() { return Err(linux_err(LinuxError::ENOTTY)); }
            entry.file_system.require_overlay_mutation()?;
            let flags = u32::from_ne_bytes(read_user_vec(&guard, arg, 4)?.try_into().unwrap());
            let cred = guard.model.cred.clone();
            drop(guard);
            let _attributes = entry.file_system.attribute_lock().lock();
            if let Some(file) = &entry.file { file.set_flags(flags, cred)?; }
            else if let Some(dir) = &entry.directory_flags {
                let mut dir = dir.lock();
                let owner = dir.meta.uid;
                dir.flags.set(flags, owner, cred)?;
            }
        }
        return Ok(0);
    }
    match request {
        #[cfg(target_arch = "riscv64")]
        crate::drivers::rtc::RTC_RD_TIME => {
            let FdKind::Char(node) = entry.kind else {
                return Err(linux_err(LinuxError::ENOTTY));
            };
            if !core::ptr::eq(node, &crate::drivers::rtc::NODE) {
                return Err(linux_err(LinuxError::ENOTTY));
            }
            let time = crate::drivers::rtc::read_time()?;
            write_user_bytes(&current_pcb().lock(), arg, &time)?;
            Ok(0)
        }
        // 阶段 8：两个块设备 ioctl。非块设备 fd 上调用返回 ENOTTY，
        // 与 Linux 一致（`ioctl(2)`: "inappropriate ioctl for device"）。
        FIONREAD => {
            let used = match &entry.kind {
                FdKind::PipeRead(pipe) | FdKind::PipeWrite(pipe) | FdKind::PipeReadWrite(pipe) => pipe.buffer.lock().len(),
                FdKind::SocketPair { rx, .. } => match &rx.datagrams {
                    Some(q) => q.next_len().unwrap_or(0), None => rx.buffer.lock().len(),
                },
                _ => return Err(linux_err(LinuxError::ENOTTY)),
            } as i32;
            write_user_bytes(&current_pcb().lock(), arg, &used.to_ne_bytes())?;
            Ok(0)
        }
        BLKGETSIZE64 | BLKSSZGET => {
            let FdKind::Block(node) = entry.kind else {
                return Err(linux_err(LinuxError::ENOTTY));
            };
            let pcb = current_pcb();
            let guard = pcb.lock();
            if request == BLKGETSIZE64 {
                let size = node.size_bytes();
                write_user_bytes(&guard, arg, &size.to_le_bytes())?;
            } else {
                let bs = node.block_size() as i32;
                write_user_bytes(&guard, arg, &bs.to_le_bytes())?;
            }
            Ok(0)
        }
        TIOCGWINSZ => {
            let pcb = current_pcb();
            let guard = pcb.lock();
            let mut ws = [0u8; 8];
            ws[0..2].copy_from_slice(&24u16.to_le_bytes()); // rows
            ws[2..4].copy_from_slice(&80u16.to_le_bytes()); // cols
            write_user_bytes(&guard, arg, &ws)?;
            Ok(0)
        }
        // 维度一：控制终端的三个操作 —— 这就是"会话"从数字变成实体的地方。
        TIOCSCTTY => {
            let pcb = current_pcb();
            let guard = pcb.lock();
            let pgid = guard.thread_group.lock().pgid;
            let mut s = guard.model.session.lock();
            s.attach(fd); // 设备标识：本项目用 fd 号代表 tty
            s.foreground = pgid;
            crate::trace_log!("ioctl: pid{} binds ctty dev {} (fg {})", guard.pid, fd, pgid);
            Ok(0)
        }
        TIOCGPGRP => {
            let pcb = current_pcb();
            let guard = pcb.lock();
            let fg = guard.model.session.lock().foreground;
            write_user_u32(&guard, arg, fg as u32)?;
            Ok(0)
        }
        TIOCSPGRP => {
            let pcb = current_pcb();
            let guard = pcb.lock();
            let raw = read_user_vec(&guard, arg, 4)?;
            let pgid = i32::from_le_bytes(raw[0..4].try_into().unwrap()) as usize;
            let sid = guard.thread_group.lock().sid;
            if !process::process_manager().lock().pgroup_in_session(pgid, sid) {
                return Err(AxError::InvalidInput);
            }
            guard.model.session.lock().foreground = pgid;
            Ok(0)
        }
        // TCGETS: 只有终端才成功。`isatty(3)` 就是靠这里的 `ENOTTY` 判断的，
        // 所以"对所有 fd 都返回 0"会让每个重定向到普通文件的程序都以为
        // 自己在跟终端说话（进而去要窗口大小、开着行缓冲）。 
        0x5401 => {
            let is_tty = match &entry.kind {
                FdKind::Stdin | FdKind::Stdout | FdKind::StdErr => true,
                FdKind::Char(node) => crate::drivers::chardev::is_tty(node),
                _ => false,
            };
            if is_tty {
                Ok(0)
            } else {
                Err(linux_err(LinuxError::ENOTTY))
            }
        }
        _ => Err(AxError::Unsupported),
    }
}

const S_IFREG: u32 = 0o100000;
const S_IFDIR: u32 = 0o040000;
const S_IFCHR: u32 = 0o020000;
const S_IFBLK: u32 = 0o060000;
const S_IFIFO: u32 = 0o010000;
const S_IFSOCK: u32 = 0o140000;

#[derive(Clone, Copy)]
struct StatInfo {
    times: memfs::FileTimes,
    dev: (u32, u32),
    ino: u64,
    mode: u32,
    nlink: u32,
    uid: u32,
    gid: u32,
    size: u64,
    blocks: u64,
    rdev: u64,
}

/// Encode the Linux asm-generic `struct stat` (128 bytes, riscv64).
fn encode_stat(info: StatInfo) -> [u8; 128] {
    let mut buf = [0u8; 128];
    let (major, minor) = info.dev;
    let dev = ((major as u64) << 8) | u64::from(minor & 0xff) | (u64::from(minor & !0xff) << 12);
    buf[..8].copy_from_slice(&dev.to_le_bytes());
    buf[8..16].copy_from_slice(&info.ino.to_le_bytes());
    buf[16..20].copy_from_slice(&info.mode.to_le_bytes());
    buf[20..24].copy_from_slice(&info.nlink.to_le_bytes());
    buf[24..28].copy_from_slice(&info.uid.to_le_bytes());
    buf[28..32].copy_from_slice(&info.gid.to_le_bytes());
    buf[32..40].copy_from_slice(&info.rdev.to_le_bytes());
    buf[48..56].copy_from_slice(&(info.size as i64).to_le_bytes());
    buf[56..60].copy_from_slice(&4096i32.to_le_bytes());
    buf[64..72].copy_from_slice(&(info.blocks as i64).to_le_bytes());
    for (off,(sec,nsec)) in [(72usize, info.times.access), (88, info.times.modify), (104, info.times.change)] {
        buf[off..off + 8].copy_from_slice(&sec.to_le_bytes());
        buf[off + 8..off + 16].copy_from_slice(&i64::from(nsec).to_le_bytes());
    }
    buf
}

/// `stat()` of a path.
///
/// The PCB lock is taken as a parameter (the callers hold it anyway) so that the
/// synthetic `/proc` entries can be described from it -- see [`crate::procfs`].
fn stat_for_path(
    guard: &axstd::sync::MutexGuard<'_, ProcessControlBlock>,
    path: &str,
    file_system: &memfs::FileSystem,
) -> AxResult<StatInfo> {
    if let Some(node) = file_system.special_node(path) { return Ok(stat_special(&node)); }
    if let Some(node) = crate::drivers::chardev::lookup(path) { return Ok(char_stat(node)); }
    if let Some(node) = crate::drivers::blockdev::lookup(path) {
        return Ok(block_stat(node));
    }
    // 阶段 8: a `/proc` pseudo file exists even though no filesystem has it.
    if let Some(entry) = crate::procfs::lookup(guard, path) {
        return Ok(StatInfo {
            dev: (0, 0), times: memfs::FileTimes::default(),
            ino: file_system.ino(path),
            mode: if entry.is_dir {
                S_IFDIR | 0o555
            } else if crate::procfs::is_writable_sysctl(path) {
                S_IFREG | 0o644
            } else {
                S_IFREG | 0o444
            },
            nlink: if entry.is_dir { 2 } else { 1 },
            uid: 0,
            gid: 0,
            size: entry.size,
            blocks: entry.size.div_ceil(512),
            rdev: 0,
        });
    }
    let m = file_system.symlink_metadata(path).or_else(|| file_system.metadata(path)).ok_or(AxError::NotFound)?;
    Ok(StatInfo { dev: file_system.mapping_device(), ..stat_from_meta(m) })
}

fn stat_from_meta(m: memfs::Meta) -> StatInfo {
    StatInfo {
        dev: (0, 0), times: m.times,
        ino: m.ino,
        mode: m.mode,
        nlink: m.nlink,
        uid: m.uid,
        gid: m.gid,
        size: m.size,
        blocks: m.blocks,
        rdev: 0,
    }
}

fn stat_special(node: &memfs::SpecialNode) -> StatInfo {
    let m = node.metadata();
    StatInfo { dev: (0, 0), times: m.times, ino: m.ino, mode: m.mode, nlink: node.links.load(Ordering::Relaxed),
        uid: m.uid, gid: m.gid, size: 0, blocks: 0, rdev: node.device as u64 }
}

fn stat_for_fd(
    guard: &axstd::sync::MutexGuard<'_, ProcessControlBlock>,
    fd: usize,
    entry: &process::FdEntry,
) -> AxResult<StatInfo> {
    if let Some(file) = &entry.fat_file { return file.metadata().map(stat_from_meta).ok_or(AxError::NotFound); }
    if let Some(node) = &entry.special { return Ok(stat_special(node)); }
    if let Some(file) = &entry.file { return Ok(stat_from_meta(file.metadata())); }
    if let Some(dir) = &entry.directory_flags { return Ok(stat_from_meta(dir.lock().meta.clone())); }
    match &entry.kind {
        FdKind::SpecialPath | FdKind::File | FdKind::Dir => stat_for_path(guard, &entry.path, &entry.file_system),
        FdKind::Stdout | FdKind::StdErr => Ok(StatInfo {
            dev: (0, 0), times: memfs::FileTimes::default(),
            ino: 0x100 + fd as u64,
            mode: S_IFCHR | 0o666,
            nlink: 1,
            uid: 0,
            gid: 0,
            size: 0,
            blocks: 0,
            rdev: 0,
        }),
        // 阶段 8：真实的 `dev_t`，`ls -l /dev` 才能打印出 `1, 3`。
        FdKind::Char(node) => Ok(char_stat(node)),
        FdKind::Block(node) => Ok(block_stat(node)),
        FdKind::SocketPair { .. } => Ok(StatInfo {
            dev: (0, 0), times: memfs::FileTimes::default(),
            ino: 0x400 + fd as u64,
            mode: S_IFSOCK | 0o600,
            nlink: 1,
            uid: 0,
            gid: 0,
            size: 0,
            blocks: 0,
            rdev: 0,
        }),
        FdKind::PipeRead(pipe) | FdKind::PipeWrite(pipe) | FdKind::PipeReadWrite(pipe) => Ok(StatInfo {
            dev: (0, 0), times: memfs::FileTimes::default(),
            ino: pipe.ino,
            mode: S_IFIFO | 0o600,
            nlink: 1,
            uid: 0,
            gid: 0,
            size: 0,
            blocks: 0,
            rdev: 0,
        }),
        FdKind::Epoll(_) => Ok(StatInfo {
            dev: (0, 0), times: memfs::FileTimes::default(),
            ino: 0x500,
            mode: 0o600,
            nlink: 1,
            uid: 0,
            gid: 0,
            size: 0,
            blocks: 0,
            rdev: 0,
        }),
        FdKind::Stdin => Ok(StatInfo {
            dev: (0, 0), times: memfs::FileTimes::default(),
            ino: 0x100 + fd as u64,
            mode: S_IFCHR | 0o666,
            nlink: 1,
            uid: 0,
            gid: 0,
            size: 0,
            blocks: 0,
            rdev: 0,
        }),
        // 维度四：三个 anon_inode 类型（`eventfd`/`timerfd`/`signalfd`/`epoll`）。
        FdKind::EventFd(_) | FdKind::TimerFd(_) | FdKind::SignalFd(_) | FdKind::Epoll(_) => {
            Ok(StatInfo {
                dev: (0, 0), times: memfs::FileTimes::default(),
                ino: 0x500 + fd as u64,
                mode: S_IFREG | 0o600,
                nlink: 1,
                uid: 0,
                gid: 0,
                size: 0,
                blocks: 0,
                rdev: 0,
            })
        }
    }
}

fn char_stat(node: &crate::drivers::chardev::CharNode) -> StatInfo {
    let permissions = 0o666;
    #[cfg(target_arch = "riscv64")]
    let permissions = if crate::drivers::cpu_latency::is_node(node) {
        crate::drivers::cpu_latency::MODE
    } else {
        permissions
    };
    StatInfo { dev: (0, 0), times: memfs::FileTimes::default(), ino: 0x10000 + node.rdev(), mode: S_IFCHR | permissions, nlink: 1,
        uid: 0, gid: 0, size: 0, blocks: 0, rdev: node.rdev() }
}

fn block_stat(node: &crate::drivers::blockdev::BlockNode) -> StatInfo {
    StatInfo {
        dev: (0, 0), times: memfs::FileTimes::default(),
        ino: 0x300 + node.rdev(),
        mode: S_IFBLK | 0o660,
        nlink: 1,
        uid: 0,
        gid: 0,
        size: node.size_bytes(),
        blocks: 0,
        rdev: node.rdev(),
    }
}

/// Encode the asm-generic 64-bit statfs ABI (15 words).
fn sys_statfs(path_ptr: usize, buf_ptr: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let path = read_user_string(&pcb.lock(), path_ptr, 4096)?;
    let path = resolve_at(AT_FDCWD as usize, &path)?;
    let stat = if crate::procfs::lookup(&pcb.lock(), &path).is_some() {
        memfs::FsStats { magic: if path.name == "/sys" || path.starts_with("/sys/") { 0x62656572 } else { 0x9fa0 }, block_size: 4096, ..Default::default() }
    } else {
        stat_for_path(&pcb.lock(), &path, &path.file_system)?;
        path.file_system.stats()?
    };
    write_statfs(buf_ptr, stat)
}

fn sys_fstatfs(fd: usize, buf_ptr: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let (entry, socket) = {
        let guard = pcb.lock();
        let table = guard.fd_table.lock();
        (table.get(fd).cloned(), table.get_socket(fd).is_some())
    };
    let pseudo = |magic| memfs::FsStats { magic, block_size: 4096, ..Default::default() };
    let stats = if let Some(entry) = entry {
        match entry.kind {
            FdKind::SocketPair { .. } => pseudo(0x534f434b), // SOCKFS_MAGIC
            FdKind::EventFd(_) | FdKind::SignalFd(_) | FdKind::TimerFd(_) | FdKind::Epoll(_) =>
                pseudo(0x09041934), // ANON_INODE_FS_MAGIC
            FdKind::PipeRead(_) | FdKind::PipeWrite(_) | FdKind::PipeReadWrite(_) if entry.special.is_none() =>
                pseudo(0x50495045), // PIPEFS_MAGIC
            _ if crate::procfs::lookup(&pcb.lock(), &entry.path).is_some() => pseudo(if entry.path == "/sys" || entry.path.starts_with("/sys/") { 0x62656572 } else { 0x9fa0 }),
            _ => entry.file_system.stats()?,
        }
    } else if socket {
        pseudo(0x534f434b)
    } else {
        return Err(AxError::BadFileDescriptor);
    };
    write_statfs(buf_ptr, stats)
}

fn write_statfs(buf_ptr: usize, stat: memfs::FsStats) -> AxResult<isize> {
    let words = [
        stat.magic, stat.block_size, stat.blocks, stat.free, stat.available,
        stat.files, stat.free_files, 0, 255, stat.block_size,
        0x20 | u64::from(stat.readonly), 0, 0, 0, 0,
    ];
    let mut buf = [0u8; 120];
    for (chunk, word) in buf.chunks_exact_mut(8).zip(words) {
        chunk.copy_from_slice(&word.to_le_bytes());
    }
    write_user_bytes(&current_pcb().lock(), buf_ptr, &buf)?;
    Ok(0)
}

/// Snapshot a descriptor first so procfs can inspect the file table itself.
fn stat_descriptor(guard: &axstd::sync::MutexGuard<'_, ProcessControlBlock>, fd: usize) -> AxResult<StatInfo> {
    let table = guard.fd_table.lock();
    let entry = table.get(fd).cloned();
    let socket = table.get_socket(fd).is_some();
    drop(table);
    if let Some(entry) = entry {
        let mut info = stat_for_fd(guard, fd, &entry)?;
        if matches!(entry.kind, FdKind::File | FdKind::Dir | FdKind::SpecialPath) {
            info.dev = entry.file_system.mapping_device();
        }
        return Ok(info);
    }
    if socket {
        return Ok(StatInfo {
            dev: (0, 0), times: memfs::FileTimes::default(), ino: 0x300 + fd as u64,
            mode: S_IFSOCK | 0o600, nlink: 1, uid: 0, gid: 0,
            size: 0, blocks: 0, rdev: 0,
        });
    }
    Err(AxError::BadFileDescriptor)
}

const STAT_NOFOLLOW: usize = 0x100;
const STAT_NO_AUTOMOUNT: usize = 0x800;
const STAT_EMPTY_PATH: usize = 0x1000;

fn stat_at(dirfd: usize, path_ptr: usize, flags: usize) -> AxResult<StatInfo> {
    let pcb = current_pcb();
    let dirfd = dirfd as i32 as isize as usize;
    let path = read_user_string(&pcb.lock(), path_ptr, 4096)?;
    if path.is_empty() && flags & STAT_EMPTY_PATH != 0 {
        let guard = pcb.lock();
        if dirfd as i32 as isize == AT_FDCWD {
            let cwd = guard.fs_context.lock().cwd.resolved()?;
            return stat_for_path(&guard, &cwd, &cwd.file_system);
        }
        return stat_descriptor(&guard, dirfd);
    }
    let path = resolve_at_with(dirfd, &path, flags & STAT_NOFOLLOW == 0)?;
    stat_for_path(&pcb.lock(), &path, &path.file_system)
}

fn sys_fstat(fd: usize, stat_ptr: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let guard = pcb.lock();
    let info = stat_descriptor(&guard, fd)?;
    write_user_bytes(&guard, stat_ptr, &encode_stat(info))?;
    Ok(0)
}

fn sys_newfstatat(dirfd: usize, path_ptr: usize, stat_ptr: usize, flags: usize) -> AxResult<isize> {
    let flags = flags as u32 as usize;
    if flags & !(STAT_NOFOLLOW | STAT_NO_AUTOMOUNT | STAT_EMPTY_PATH) != 0 {
        return Err(AxError::InvalidInput);
    }
    let info = stat_at(dirfd, path_ptr, flags)?;
    write_user_bytes(&current_pcb().lock(), stat_ptr, &encode_stat(info))?;
    Ok(0)
}

fn sys_statx(dirfd: usize, path_ptr: usize, flags: usize, mask: usize, buf_ptr: usize) -> AxResult<isize> {
    const SYNC_TYPE: usize = 0x6000; // FORCE_SYNC and DONT_SYNC are mutually exclusive
    const STATX_RESERVED: u32 = 0x8000_0000;
    let flags = flags as u32 as usize;
    if flags & !(STAT_NOFOLLOW | STAT_NO_AUTOMOUNT | STAT_EMPTY_PATH | SYNC_TYPE) != 0
        || flags & SYNC_TYPE == SYNC_TYPE || mask as u32 & STATX_RESERVED != 0 {
        return Err(AxError::InvalidInput);
    }
    let info = stat_at(dirfd, path_ptr, flags)?;
    let mut buf = [0u8; 256];
    buf[0..4].copy_from_slice(&0x7ffu32.to_le_bytes()); // STATX_BASIC_STATS
    buf[4..8].copy_from_slice(&4096u32.to_le_bytes());
    buf[136..140].copy_from_slice(&info.dev.0.to_le_bytes());
    buf[140..144].copy_from_slice(&info.dev.1.to_le_bytes());
    let raw_dev = info.rdev as u32;
    buf[128..132].copy_from_slice(&((raw_dev >> 8) & 0xfff).to_le_bytes());
    buf[132..136].copy_from_slice(&((raw_dev & 0xff) | ((raw_dev >> 12) & 0xfff00)).to_le_bytes());
    buf[20..24].copy_from_slice(&info.uid.to_le_bytes());
    buf[24..28].copy_from_slice(&info.gid.to_le_bytes());
    buf[16..20].copy_from_slice(&info.nlink.to_le_bytes());
    buf[28..30].copy_from_slice(&(info.mode as u16).to_le_bytes());
    buf[32..40].copy_from_slice(&info.ino.to_le_bytes());
    buf[40..48].copy_from_slice(&info.size.to_le_bytes());
    buf[48..56].copy_from_slice(&info.blocks.to_le_bytes());
    for (off,(sec,nsec)) in [(64usize, info.times.access), (96, info.times.change), (112, info.times.modify)] {
        buf[off..off + 8].copy_from_slice(&sec.to_le_bytes());
        buf[off + 8..off + 12].copy_from_slice(&nsec.to_le_bytes());
    }

    write_user_bytes(&current_pcb().lock(), buf_ptr, &buf)?;
    Ok(0)
}

fn sys_utimensat(dirfd: usize, path_ptr: usize, times_ptr: usize, flags: usize) -> AxResult<isize> {
    const NOFOLLOW: usize = 0x100;
    const EMPTY_PATH: usize = 0x1000;
    const NOW: i64 = (1 << 30) - 1;
    const OMIT: i64 = (1 << 30) - 2;
    let pcb = current_pcb();
    let now = memfs::timestamp();
    let mut times = [Some(now); 2];
    let mut both_now = true;
    if times_ptr != 0 {
        let raw = read_user_vec(&pcb.lock(), times_ptr, 32)?;
        for (i, spec) in raw.chunks_exact(16).enumerate() {
            let sec = i64::from_le_bytes(spec[..8].try_into().unwrap());
            let nsec = i64::from_le_bytes(spec[8..].try_into().unwrap());
            both_now &= nsec == NOW;
            times[i] = match nsec {
                NOW => Some(now),
                OMIT => None,
                0..1_000_000_000 => Some((sec, nsec as u32)),
                _ => return Err(AxError::InvalidInput),
            };
        }
        if times == [None, None] { return Ok(0); }
    }

    let cred = pcb.lock().model.cred.clone();
    if flags & !(NOFOLLOW | EMPTY_PATH) != 0 { return Err(AxError::InvalidInput); }
    let update = memfs::TimeUpdate { times, now, both_now };
    let path = if path_ptr == 0 {
        if flags != 0 { return Err(AxError::InvalidInput); }
        String::new()
    } else {
        let name = read_user_string(&pcb.lock(), path_ptr, 4096)?;
        if name.is_empty() && flags & EMPTY_PATH == 0 { return Err(AxError::NotFound); }
        name
    };
    if path.is_empty() && dirfd as isize != AT_FDCWD {
        let entry = fd_entry_of(dirfd)?;
        entry.file_system.require_writable()?;
        if entry.flags & process::O_PATH != 0 && path_ptr == 0 { return Err(AxError::BadFileDescriptor); }
        if let Some(file) = entry.fat_file { file.set_times(&update,&cred)?; return Ok(0); }
        if let Some(file) = entry.file {
            file.set_times(&update, &cred)?;
            return Ok(0);
        }
        if let Some(dir) = entry.directory_flags {
            dir.lock().set_times(&update, &cred)?;
            return Ok(0);
        }
        if let Some(node) = entry.special {
            node.set_times(&update, &cred)?;
            return Ok(0);
        }
        if !matches!(entry.kind, FdKind::Dir | FdKind::File) { return Err(AxError::OperationNotSupported); }
        entry.file_system.set_times(&entry.path, &update, &cred)?;
    } else {
        if path_ptr == 0 { return Err(AxError::BadAddress); }
        let path = resolve_at_with(dirfd, if path.is_empty() { "." } else { &path }, flags & NOFOLLOW == 0)?;
        path.file_system.set_times(&path, &update, &cred)?;
    }
    Ok(0)
}

fn sys_faccessat(dirfd: usize, path_ptr: usize, mode: usize, flags: usize) -> AxResult<isize> {
    const NOFOLLOW: usize = 0x100;
    const EACCESS: usize = 0x200;
    const EMPTY_PATH: usize = 0x1000;
    if mode & !7 != 0 || flags & !(NOFOLLOW | EACCESS | EMPTY_PATH) != 0 {
        return Err(AxError::InvalidInput);
    }
    let pcb = current_pcb();
    let (path, mut cred) = {
        let guard = pcb.lock();
        (read_user_string(&guard, path_ptr, 4096)?, guard.model.cred.clone())
    };
    if flags & EACCESS == 0 {
        cred.fsuid = cred.uid;
        cred.fsgid = cred.gid;
    }
    let (info, fs) = if path.is_empty() && flags & EMPTY_PATH != 0 {
        let guard = pcb.lock();
        if dirfd as i32 as isize == AT_FDCWD {
            let cwd = guard.fs_context.lock().cwd.resolved()?;
            (stat_for_path(&guard, &cwd, &cwd.file_system)?, cwd.file_system)
        } else {
            let entry = guard.fd_table.lock().get(dirfd).cloned().ok_or(AxError::BadFileDescriptor)?;
            (stat_for_fd(&guard, dirfd, &entry)?, entry.file_system)
        }
    } else {
        let resolved = resolve_at_as(dirfd, &path, flags & NOFOLLOW == 0, Some(cred.clone()))?;
        (stat_for_path(&pcb.lock(), &resolved, &resolved.file_system)?, resolved.file_system)
    };
    if !cred.allows_mode(info.mode, info.uid, info.gid, mode as u32) {
        return Err(AxError::PermissionDenied);
    }
    if mode & 2 != 0 && matches!(info.mode & 0o170000, S_IFDIR | S_IFREG) {
        fs.require_writable()?;
    }
    Ok(0)
}

fn directory_entries(
    guard: &axstd::sync::MutexGuard<'_, ProcessControlBlock>,
    entry: &process::FdEntry,
) -> AxResult<Vec<memfs::DirectoryRecord>> {
    use memfs::DirectoryRecord;
    if let Some(records) = entry.file.as_ref().and_then(memfs::FileHandle::ext2_directory_entries) {
        return records;
    }
    let names = match crate::procfs::entries(guard, &entry.path) {
        Some(names) => names,
        None => entry.file_system.list_dir(&entry.path).ok_or(AxError::NotADirectory)?,
    };


    let mut entries = Vec::with_capacity(names.len() + 2);
    let record = |name: String, kind| DirectoryRecord { name: name.into_bytes(), kind, ino: None };
    entries.push(record(String::from("."), 4));
    entries.push(record(String::from(".."), 4));
    let fd_links = crate::procfs::is_fd_dir(guard, &entry.path);
    for (name, is_dir) in names {
        entries.push(record(name, if fd_links { 10 } else if is_dir { 4 } else { 8 }));
    }
    if entry.path == "/dev" {
        for node in crate::drivers::blockdev::nodes() {
            if let Some(entry) = entries.iter_mut().find(|entry| entry.name == node.name.as_bytes()) {
                entry.kind = 6; // DT_BLK
            } else {
                entries.push(record(String::from(node.name), 6));
            }
        }
    }
    Ok(entries)
}

/// sys_getdents64: Fill the user buffer with Linux `linux_dirent64` records.
fn sys_getdents64(fd: usize, dirp: usize, count: usize) -> AxResult<isize> {
    let count = crate::uaccess::clamp_rw_count(count);
    let mut entry = fd_entry_of(fd)?;
    if entry.flags & process::O_PATH != 0 { return Err(AxError::BadFileDescriptor); }
    entry.path = memfs::DirectoryRef::from_fd(&entry)?.resolved()?.name;
    let snapshot = entry.directory_entries.as_ref().ok_or(AxError::NotADirectory)?;
    let pcb = current_pcb();
    let guard = pcb.lock();
    let mut offset = entry.offset.lock();
    let start = *offset as usize;
    let mut entries = snapshot.lock();
    if start == 0 || entries.is_empty() {
        *entries = directory_entries(&guard, &entry)?;
    }
    if start >= entries.len() {
        return Ok(0);
    }

    let mut out = Vec::new();
    let mut idx = start;
    while idx < entries.len() {
        let memfs::DirectoryRecord { name, kind: ty, ino: stored_ino } = &entries[idx];
        let name_len = name.len();
        let reclen = (19 + name_len + 1 + 7) & !7;
        if out.len() + reclen > count {
            if out.is_empty() {
                return Err(AxError::InvalidInput);
            }
            break;
        }
        let ino = if let Some(ino) = stored_ino {
            *ino
        } else {
            let name = core::str::from_utf8(name).map_err(|_| AxError::Io)?;
            let full = if name == "." {
                entry.path.clone()
            } else if name == ".." {
                match entry.path.rfind('/') {
                    Some(0) | None => String::from("/"),
                    Some(i) => String::from(&entry.path[..i]),
                }
            } else if entry.path == "/" {
                alloc::format!("/{}", name)
            } else {
                alloc::format!("{}/{}", entry.path, name)
            };
            if *ty == 6 {
                crate::drivers::blockdev::lookup(&full).map_or(0, |node| block_stat(node).ino)
            } else if name == ".." {
                memfs::filesystem(&full).ino(&full)
            } else {
                entry.file_system.ino(&full)
            }
        };

        let base = out.len();
        out.resize(base + reclen, 0);
        out[base..base + 8].copy_from_slice(&ino.to_le_bytes());
        out[base + 8..base + 16].copy_from_slice(&((idx + 1) as i64).to_le_bytes());
        out[base + 16..base + 18].copy_from_slice(&(reclen as u16).to_le_bytes());
        out[base + 18] = *ty;
        out[base + 19..base + 19 + name_len].copy_from_slice(name);
        idx += 1;
    }
    write_user_bytes(&guard, dirp, &out)?;
    *offset = idx as u64;
    Ok(out.len() as isize)
}

// ============================================================
// File system syscalls
// ============================================================

/// sys_chdir: Change current working directory.
fn sys_chdir(path_ptr: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let path = {
        let guard = pcb.lock();
        read_user_string(&guard, path_ptr, 4096)?
    };
    let path = resolve_at(AT_FDCWD as usize, &path)?;
    change_directory(path)
}

fn sys_fchdir(fd: usize) -> AxResult<isize> {
    let entry = fd_entry_of(fd)?;
    let dir = memfs::DirectoryRef::from_fd(&entry)?;
    check_directory_search(&dir)?;
    current_pcb().lock().fs_context.lock().cwd = dir;
    Ok(0)
}

fn check_directory_search(dir: &memfs::DirectoryRef) -> AxResult {
    let pcb = current_pcb();
    let guard = pcb.lock();
    let info = if let Some(meta) = dir.pinned_metadata() { stat_from_meta(meta) } else {
        let path = dir.resolved()?;
        stat_for_path(&guard, &path, &path.file_system)?
    };
    if info.mode & 0o170000 != S_IFDIR { return Err(AxError::NotADirectory); }
    if !guard.model.cred.allows_mode(info.mode, info.uid, info.gid, 1) {
        return Err(AxError::PermissionDenied);
    }
    Ok(())
}

fn change_directory(path: memfs::ResolvedPath) -> AxResult<isize> {
    let dir = memfs::DirectoryRef::pin(path);
    check_directory_search(&dir)?;
    current_pcb().lock().fs_context.lock().cwd = dir;
    Ok(0)
}

fn sys_chroot(path_ptr: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let name = read_user_string(&pcb.lock(), path_ptr, 4096)?;
    let path = resolve_at(AT_FDCWD as usize, &name)?;
    let dir = memfs::DirectoryRef::pin(path);
    check_directory_search(&dir)?;
    if !pcb.lock().model.cred.is_root() { return Err(LinuxError::EPERM.into()); }
    pcb.lock().fs_context.lock().root = dir;
    Ok(0)
}

/// The return count for getcwd includes the terminating zero.
fn sys_getcwd(buf_ptr: usize, size: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let guard = pcb.lock();
    let context = guard.fs_context.lock().clone();
    let cwd = context.cwd.resolved()?;
    let root = context.root.resolved()?;
    let path = if root.name == "/" { cwd.name }
        else if cwd.name == root.name && cwd.file_system.same_as(&root.file_system) { String::from("/") }
        else if let Some(rest) = cwd.strip_prefix(&root.name).filter(|s| s.starts_with('/')) { String::from(rest) }
        else { alloc::format!("(unreachable){}", cwd.name) };
    let bytes = path.as_bytes();
    if bytes.len() + 1 > size { return Err(linux_err(LinuxError::ERANGE)); }
    write_user_bytes(&guard, buf_ptr, bytes)?;
    write_user_bytes(&guard, buf_ptr + bytes.len(), &[0])?;
    Ok((bytes.len() + 1) as isize)
}

/// sys_pipe2: Create a real shared-buffer pipe.
fn sys_pipe2(pipefd_ptr: usize, flags: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let guard = pcb.lock();
    let mut fd_table = guard.fd_table.lock();
    if flags & !((O_CLOEXEC | process::O_NONBLOCK | process::O_DIRECT | process::O_EXCL) as usize) != 0 {
        return Err(AxError::InvalidInput);
    }
    if flags as u32 & process::O_EXCL != 0 { return Err(linux_err(LinuxError::ENOPKG)); }
    let fd_flags = flags as u32;
    let (r, w) = fd_table.create_pipe(guard.nofile_limit(), guard.model.cred.uid, guard.model.cred.is_root(), fd_flags)
        .ok_or(AxError::TooManyOpenFiles)?;
    let pipefds = [r as u32, w as u32];
    let mut bytes = [0u8; 8];
    bytes[0..4].copy_from_slice(&pipefds[0].to_le_bytes());
    bytes[4..8].copy_from_slice(&pipefds[1].to_le_bytes());
    if let Err(err) = write_user_bytes(&guard, pipefd_ptr, &bytes) {
        let _ = fd_table.close(r);
        let _ = fd_table.close(w);
        return Err(err);
    }
    Ok(0)
}

fn sys_mknodat(dirfd: usize, path_ptr: usize, mode: u32, device: u32) -> AxResult<isize> {
    let pcb = current_pcb();
    let (name, cred, mask) = {
        let guard = pcb.lock();
        let mask = guard.fs_context.lock().umask as u32;
        (read_user_string(&guard, path_ptr, 4096)?, guard.model.cred.clone(), mask)
    };
    if name.is_empty() { return Err(AxError::NotFound); }
    let path = resolve_at_nofollow(dirfd, &name)?;
    path.file_system.require_writable()?;
    if path.file_system.exists(&path) || path.file_system.read_link(&path).is_some() {
        return Err(AxError::AlreadyExists);
    }
    let file_type = mode & 0o170000;
    let kind = match file_type {
        0 | S_IFREG => memfs::CreateKind::Regular,
        S_IFIFO => memfs::CreateKind::Special { file_type, device: 0 },
        S_IFCHR | S_IFBLK if cred.is_root() => memfs::CreateKind::Special { file_type, device },
        S_IFCHR | S_IFBLK | S_IFDIR => return Err(linux_err(LinuxError::EPERM)),
        _ => return Err(AxError::InvalidInput),
    };
    path.file_system.create_user_node(&path, kind, true, mode & !mask & 0o7777, cred)?;
    Ok(0)
}

fn sys_mkdirat(dirfd: usize, path_ptr: usize, mode: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let path = {
        let guard = pcb.lock();
        read_user_string(&guard, path_ptr, 4096)?
    };
    // mkdir creates the final directory even when the caller spells it "dir/".
    let leaf = path.trim_end_matches('/');
    let leaf = if leaf.is_empty() && !path.is_empty() { "/" } else { leaf };
    let path = resolve_at_nofollow(dirfd, leaf)?;
    if stat_for_path(&pcb.lock(), &path, &path.file_system).is_ok() {
        return Err(AxError::AlreadyExists);
    }
    path.file_system.require_writable()?;
    let guard = pcb.lock();
    let mode = mode & !guard.fs_context.lock().umask;
    path.file_system.create_user_node(&path, memfs::CreateKind::Directory, true, mode as u32, guard.model.cred.clone())?;
    Ok(0)
}

fn sys_unlinkat(dirfd: usize, path_ptr: usize, flags: usize) -> AxResult<isize> {
    const AT_REMOVEDIR: usize = 0x200;
    let pcb = current_pcb();
    let path = {
        let guard = pcb.lock();
        read_user_string(&guard, path_ptr, 4096)?
    };
    if flags & !AT_REMOVEDIR != 0 {
        return Err(AxError::InvalidInput);
    }
    let last = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    let resolved = resolve_at_nofollow(dirfd, &path)?;
    if flags & AT_REMOVEDIR != 0 {
        if last == "." { return Err(AxError::InvalidInput); }
        if last == ".." { return Err(AxError::DirectoryNotEmpty); }
    }
    let path = resolved;
    let cred = pcb.lock().model.cred.clone();
    let _attributes = path.file_system.attribute_lock().lock();
    let is_link = path.file_system.read_link(&path).is_some();
    let is_dir = !is_link && path.file_system.is_dir(&path);
    if flags & AT_REMOVEDIR != 0 {
        if memfs::mount_covers_path(&path) {
            return Err(linux_err(LinuxError::EBUSY));
        }
        if !is_dir {
            return Err(AxError::NotADirectory);
        }
        path.file_system.check_unlink_parent(&path, &cred)?;
        path.file_system.require_writable()?;
        if let Some((volume, rel)) = path.file_system.vfat_path(&path) { volume.remove(rel)?; return Ok(0); }
        if let Some((volume, rel)) = path.file_system.ext2_path(&path) { volume.remove(rel, true)?; return Ok(0); }
        if path.file_system.remove_dir(&path) { Ok(0) } else { Err(AxError::DirectoryNotEmpty) }
    } else {
        if is_dir {
            return Err(AxError::IsADirectory);
        }
        path.file_system.check_unlink_parent(&path, &cred)?;
        path.file_system.require_writable()?;
        if let Some((volume, rel)) = path.file_system.vfat_path(&path) { volume.remove(rel)?; return Ok(0); }
        if let Some((volume, rel)) = path.file_system.ext2_path(&path) { volume.remove(rel, false)?; return Ok(0); }
        if path.file_system.remove_file(&path) { Ok(0) } else { Err(AxError::NotFound) }
    }
}

fn sys_linkat(
    olddirfd: usize,
    oldpath_ptr: usize,
    newdirfd: usize,
    newpath_ptr: usize,
    _flags: usize,
) -> AxResult<isize> {
    let pcb = current_pcb();
    let (old, new) = {
        let guard = pcb.lock();
        (
            read_user_string(&guard, oldpath_ptr, 4096)?,
            read_user_string(&guard, newpath_ptr, 4096)?,
        )
    };
    let old = resolve_at_nofollow(olddirfd, &old)?;
    let new = resolve_at_nofollow(newdirfd, &new)?;
    if let Some(node) = old.file_system.special_node(&old) {
        let cred = pcb.lock().model.cred.clone();
        if cred.fsuid != 0 && cred.fsuid != node.metadata().uid {
            return Err(linux_err(LinuxError::EPERM));
        }
        new.file_system.check_special_parent(&new, &cred, false)?;
    }
    if !old.file_system.exists(&old) {
        return Err(AxError::NotFound);
    }
    if new.file_system.exists(&new) {
        return Err(AxError::AlreadyExists);
    }
    if !old.file_system.same_as(&new.file_system) {
        return Err(linux_err(LinuxError::EXDEV));
    }
    new.file_system.require_overlay_mutation()?;
    let cred = pcb.lock().model.cred.clone();
    let _attributes = new.file_system.attribute_lock().lock();
    old.file_system.check_attr_change(&old)?;
    new.file_system.check_child_change(&new, true)?;
    if let (Some((volume, src)), Some((_, dst))) = (old.file_system.ext2_path(&old), new.file_system.ext2_path(&new)) {
        new.file_system.check_special_parent(&new, &cred, false)?;
        volume.link(src, dst)?;
        return Ok(0);
    }
    if old.file_system.link(&old, &new) { Ok(0) } else { Err(AxError::Io) }
}

fn sys_renameat(
    olddirfd: usize,
    oldpath_ptr: usize,
    newdirfd: usize,
    newpath_ptr: usize,
    flags: u32,
) -> AxResult<isize> {
    const RENAME_NOREPLACE: u32 = 1;
    const RENAME_EXCHANGE: u32 = 2;
    if !matches!(flags, 0 | RENAME_NOREPLACE | RENAME_EXCHANGE) {
        return Err(AxError::InvalidInput);
    }
    let no_replace = flags == RENAME_NOREPLACE;
    let pcb = current_pcb();
    let (old, new) = {
        let guard = pcb.lock();
        (
            read_user_string(&guard, oldpath_ptr, 4096)?,
            read_user_string(&guard, newpath_ptr, 4096)?,
        )
    };
    if old.is_empty() || new.is_empty() { return Err(AxError::NotFound); }
    let special_leaf = |path: &str| matches!(path.trim_end_matches('/').rsplit('/').next(), Some("" | "." | ".."));
    let old_special = special_leaf(&old);
    let new_special = special_leaf(&new);
    let old = resolve_at_nofollow(olddirfd, &old)?;
    let new = resolve_at_nofollow(newdirfd, &new)?;
    let fs = &old.file_system;
    if !fs.same_as(&new.file_system) {
        return Err(linux_err(LinuxError::EXDEV));
    }
    if old_special || new_special {
        return Err(if !old_special && no_replace { AxError::AlreadyExists } else { LinuxError::EBUSY.into() });
    }
    if memfs::mount_covers_path(&old) || memfs::mount_covers_path(&new) {
        return Err(linux_err(LinuxError::EBUSY));
    }
    let cred = pcb.lock().model.cred.clone();
    let _writer = fs.open_writer()?;
    let _attributes = fs.attribute_lock().lock();
    let source_link = fs.read_link(&old).is_some();
    let source = (!source_link).then(|| fs.metadata(&old)).flatten();
    if !source_link && source.is_none() {
        return Err(AxError::NotFound);
    }
    let target_link = fs.read_link(&new).is_some();
    let target = (!target_link).then(|| fs.metadata(&new)).flatten();
    let new_exists = target_link || target.is_some();
    let cross_parent = old.name.rsplit_once('/').map(|(parent, _)| parent)
        != new.name.rsplit_once('/').map(|(parent, _)| parent);
    let denies_directory_move = |meta: &memfs::Meta| meta.is_dir && !meta.allows(&cred, 2);
    if no_replace && new_exists { return Err(AxError::AlreadyExists); }
    if flags == RENAME_EXCHANGE {
        if !new_exists { return Err(AxError::NotFound); }
        if fs.is_vfat() || fs.ext2_path(&old).is_some() { return Err(AxError::InvalidInput); }
        if old.name == new.name { return Ok(0); }
        fs.check_unlink_parent(&old, &cred)?;
        fs.check_unlink_parent(&new, &cred)?;
        if cross_parent && (source.as_ref().is_some_and(denies_directory_move)
            || target.as_ref().is_some_and(denies_directory_move)) {
            return Err(AxError::PermissionDenied);
        }
        fs.exchange(&old, &new)?;
        return Ok(0);
    }
    if let (Some((volume, src)), Some((_, dst))) = (fs.vfat_path(&old), fs.vfat_path(&new)) {
        fs.check_special_parent(&old, &cred, true)?;
        fs.check_special_parent(&new, &cred, new_exists)?;
        volume.rename(src, dst, no_replace)?;
        return Ok(0);
    }
    if no_replace {
        fs.check_unlink_parent(&old, &cred)?;
        fs.check_special_parent(&new, &cred, false)?;
        if cross_parent && source.as_ref().is_some_and(denies_directory_move) {
            return Err(AxError::PermissionDenied);
        }
    } else if fs.special_node(&old).is_some() || fs.special_node(&new).is_some() {
        fs.check_special_parent(&old, &cred, true)?;
        fs.check_special_parent(&new, &cred, new_exists)?;
    }
    if old.name == new.name {
        return Ok(0);
    }
    if !no_replace {
        fs.check_child_change(&old, false)?;
        fs.check_attr_change(&old)?;
    }
    fs.check_child_change(&new, !new_exists)?;
    if new_exists { fs.check_attr_change(&new)?; }
    if let (Some((volume, src)), Some((_, dst))) = (fs.ext2_path(&old), fs.ext2_path(&new)) {
        if !no_replace {
            fs.check_special_parent(&old, &cred, true)?;
            fs.check_special_parent(&new, &cred, new_exists)?;
        }
        volume.rename(src, dst, no_replace)?;
        return Ok(0);
    }
    if source.is_some_and(|meta| meta.is_dir) {
        fs.rename_directory(&old, &new, no_replace)?;
    } else {
        if target.is_some_and(|meta| meta.is_dir) { return Err(AxError::IsADirectory); }
        fs.rename(&old, &new, no_replace)?;
    }
    Ok(0)
}

/// Mount a RAM filesystem or FAT volume over an existing directory.
/// Parse tmpfs size in bytes, binary units or a percentage of physical RAM.
fn tmpfs_size(options: &str) -> AxResult<Option<usize>> {
    if options.is_empty() { return Ok(None); }
    let value = options.strip_prefix("size=").ok_or(AxError::InvalidInput)?;
    let digits = value.trim_end_matches(|c: char| c.is_ascii_alphabetic() || c == '%');
    let count = digits.parse::<usize>().map_err(|_| AxError::InvalidInput)?;
    let suffix = &value[digits.len()..];
    let bytes = if suffix == "%" {
        axalloc::global_allocator().managed_memory().0.checked_mul(count).map(|n| n / 100)
    } else {
        let unit = match suffix.as_bytes() {
            b"" => 1, b"K" | b"k" => 1 << 10, b"M" | b"m" => 1 << 20,
            b"G" | b"g" => 1 << 30, b"T" | b"t" => 1usize << 40,
            _ => return Err(AxError::InvalidInput),
        };
        count.checked_mul(unit)
    }.ok_or(AxError::InvalidInput)?;
    Ok(Some(if bytes == 0 { usize::MAX } else { bytes.div_ceil(PAGE_SIZE_4K) }))
}

#[derive(Clone, Copy, PartialEq)]
enum MountType { Tmpfs, Ramfs, Vfat, Ext2 }

const FILESYSTEMS: &[(&str, MountType)] = &[
    ("tmpfs", MountType::Tmpfs),
    ("ramfs", MountType::Ramfs),
    ("vfat", MountType::Vfat),
    #[cfg(target_arch = "riscv64")]
    ("ext2", MountType::Ext2),
];

pub(super) fn mountable_filesystems() -> Vec<u8> {
    let mut text = String::new();
    for &(name, kind) in FILESYSTEMS {
        if matches!(kind, MountType::Tmpfs | MountType::Ramfs) { text.push_str("nodev"); }
        text.push('\t');
        text.push_str(name);
        text.push('\n');
    }
    text.into_bytes()
}

fn sys_mount(
    source_ptr: usize,
    target_ptr: usize,
    fstype_ptr: usize,
    flags: usize,
    data_ptr: usize,
) -> AxResult<isize> {
    const MS_RDONLY: usize = 1;
    const MS_REMOUNT: usize = 32;
    if flags & !(MS_RDONLY | MS_REMOUNT) != 0 {
        return Err(AxError::InvalidInput);
    }
    let pcb = current_pcb();
    let (target, source, fstype, options) = {
        let guard = pcb.lock();
        if !guard.model.cred.is_root() { return Err(linux_err(LinuxError::EPERM)); }
        let target = read_user_string(&guard, target_ptr, 4096)?;
        let options = if data_ptr != 0 { read_user_string(&guard, data_ptr, 4096)? } else { String::new() };
        if flags & MS_REMOUNT != 0 {
            (target, String::new(), String::new(), options)
        } else {
            let src = if source_ptr == 0 { String::new() } else { read_user_string(&guard, source_ptr, 4096)? };
            (target, src, read_user_string(&guard, fstype_ptr, 32)?, options)
        }
    };
    let target = resolve_at(AT_FDCWD as usize, &target)?.name;
    if flags & MS_REMOUNT != 0 {
        memfs::remount_memory(&target, flags & MS_RDONLY != 0, tmpfs_size(&options)?)?;
        return Ok(0);
    }
    let kind = FILESYSTEMS.iter().find(|(name, _)| *name == fstype).map(|&(_, kind)| kind)
        .ok_or_else(|| linux_err(LinuxError::ENODEV))?;
    if kind != MountType::Tmpfs && !options.is_empty() { return Err(AxError::InvalidInput); }
    match kind {
        MountType::Tmpfs => memfs::mount_memory(&target, "tmpfs", flags & MS_RDONLY != 0, tmpfs_size(&options)?)?,
        MountType::Ramfs => memfs::mount_memory(&target, "ramfs", flags & MS_RDONLY != 0, None)?,
        MountType::Vfat | MountType::Ext2 => {
            let source = resolve_at(AT_FDCWD as usize, &source)?;
            let disk = crate::drivers::blockdev::lookup(&source)
                .and_then(|node| node.device())
                .ok_or_else(|| linux_err(LinuxError::ENOTBLK))?;
            let readonly = flags & MS_RDONLY != 0;
            if kind == MountType::Ext2 {
                memfs::mount_ext2(&target, crate::ext2::Volume::mount(disk, readonly)?, readonly)?;
            } else {
                memfs::mount_vfat(&target, crate::vfat::Volume::mount(disk, !readonly)?)?;
            }
        }
    }
    Ok(0)
}

/// Unmount the current filesystem and uncover the original directory.
fn sys_umount2(target_ptr: usize, flags: usize) -> AxResult<isize> {
    if flags != 0 {
        return Err(AxError::InvalidInput);
    }
    let target = {
        let pcb = current_pcb();
        let guard = pcb.lock();
        if !guard.model.cred.is_root() { return Err(linux_err(LinuxError::EPERM)); }
        read_user_string(&guard, target_ptr, 4096)?
    };
    // The busy check counts filesystem references, so keep only the resolved name.
    let target = resolve_at(AT_FDCWD as usize, &target)?.name;
    memfs::unmount(&target)?;
    Ok(0)
}

/// sys_symlinkat: Create a symbolic link.
fn sys_symlinkat(target_ptr: usize, newdirfd: usize, linkpath_ptr: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let (target, linkpath) = {
        let guard = pcb.lock();
        (
            read_user_string(&guard, target_ptr, 4096)?,
            read_user_string(&guard, linkpath_ptr, 4096)?,
        )
    };
    let linkpath = resolve_at_nofollow(newdirfd, &linkpath)?;
    linkpath.file_system.require_overlay_mutation()?;
    let cred = pcb.lock().model.cred.clone();
    let _attributes = linkpath.file_system.attribute_lock().lock();
    linkpath.file_system.check_child_change(&linkpath, true)?;
    if let Some((volume, relative)) = linkpath.file_system.ext2_path(&linkpath) {
        linkpath.file_system.check_special_parent(&linkpath, &cred, false)?;
        volume.symlink(&target, relative, cred.fsuid, cred.fsgid)?;
        return Ok(0);
    }
    if linkpath.file_system.create_symlink_owned(&target, &linkpath, cred.fsuid, cred.fsgid) {
        Ok(0)
    } else if linkpath.file_system.exists(&linkpath) {
        Err(AxError::AlreadyExists)
    } else {
        Err(AxError::NotFound)
    }
}

/// sys_readlinkat: Read value of a symbolic link.
fn sys_readlinkat(dirfd: usize, path_ptr: usize, buf_ptr: usize, bufsiz: usize) -> AxResult<isize> {
    let bufsiz = bufsiz as i32;
    if bufsiz <= 0 { return Err(AxError::InvalidInput); }
    let bufsiz = bufsiz as usize;
    let pcb = current_pcb();
    let path = {
        let guard = pcb.lock();
        read_user_string(&guard, path_ptr, 4096)?
    };
    if path.is_empty() {
        if dirfd as i32 as isize == AT_FDCWD { return Err(AxError::NotFound); }
        let guard = pcb.lock();
        let table = guard.fd_table.lock();
        if table.get_socket(dirfd).is_some() { return Err(AxError::NotFound); }
        let entry = table.get(dirfd).ok_or(AxError::BadFileDescriptor)?;
        let target = entry.link_target.clone().ok_or(AxError::NotFound)?;
        drop(table);
        let count = target.len().min(bufsiz);
        write_user_bytes(&guard, buf_ptr, &target.as_bytes()[..count])?;
        return Ok(count as isize);
    }
    let path = resolve_at_nofollow(dirfd, &path)?;

    let proc_fd_target = crate::procfs::fd_link(&pcb.lock(), &path);
    if let Some(target) = proc_fd_target {
        let n = target.len().min(bufsiz);
        write_user_bytes(&pcb.lock(), buf_ptr, &target[..n])?;
        return Ok(n as isize);
    }
    let target = if crate::procfs::is_self_exe(&pcb.lock(), &path) {
        // `/proc/self/exe` (and `/proc/thread-self/exe`, `/proc/<tgid>/exe`):
        // the magic link that points at the running program. 阶段 8 keeps the
        // procfs knowledge in `crate::procfs`, so this is a predicate rather
        // than a string comparison.
        let guard = pcb.lock();
        guard.exe_path.lock().clone()
    } else if let Some(t) = path.file_system.read_link(&path) {
        t
    } else if crate::procfs::lookup(&pcb.lock(), &path).is_some() {
        // A synthetic regular file, not a symbolic link.
        return Err(AxError::InvalidInput);
    } else if path.file_system.exists(&path) {
        return Err(AxError::InvalidInput);
    } else {
        return Err(AxError::NotFound);
    };

    let n = target.len().min(bufsiz);
    let guard = pcb.lock();
    write_user_bytes(&guard, buf_ptr, &target.as_bytes()[..n])?;
    Ok(n as isize)
}

fn change_fd_attr(fd: usize, change: memfs::AttrChange, allow_path: bool) -> AxResult<isize> {
    let entry = fd_entry_of(fd)?;
    if !allow_path && entry.flags & process::O_PATH != 0 { return Err(AxError::BadFileDescriptor); }
    entry.file_system.require_writable()?;
    let cred = current_pcb().lock().model.cred.clone();
    if let Some(file) = &entry.fat_file { file.set_attr(change,&cred)?; }
    else if let Some(node) = &entry.special { node.change_attr(change, &cred)?; }
    else if let Some(file) = &entry.file { file.change_attr(change, &cred)?; }
    else if let Some(dir) = &entry.directory_flags { dir.lock().change_attr(change, &cred)?; }
    else if matches!(entry.kind, FdKind::File | FdKind::Dir | FdKind::SpecialPath) {
        entry.file_system.change_attr(&entry.path, change, &cred)?;
    } else {
        return Err(AxError::InvalidInput);
    }
    Ok(0)
}

fn change_path_attr(dirfd: usize, path_ptr: usize, flags: usize, change: memfs::AttrChange) -> AxResult<isize> {
    const AT_EMPTY_PATH: usize = 0x1000;
    const AT_SYMLINK_NOFOLLOW: usize = 0x100;
    if flags & !(AT_EMPTY_PATH | AT_SYMLINK_NOFOLLOW) != 0 { return Err(AxError::InvalidInput); }
    let pcb = current_pcb();
    let (name, cred) = {
        let guard = pcb.lock();
        (read_user_string(&guard, path_ptr, 4096)?, guard.model.cred.clone())
    };
    let name = if name.is_empty() {
        if flags & AT_EMPTY_PATH == 0 { return Err(AxError::NotFound); }
        if dirfd as isize != AT_FDCWD { return change_fd_attr(dirfd, change, true); }
        "."
    } else { &name };
    let path = resolve_at_with(dirfd, name, flags & AT_SYMLINK_NOFOLLOW == 0)?;
    path.file_system.change_attr(&path, change, &cred)?;
    Ok(0)
}

fn sys_fchmodat(dirfd: usize, path_ptr: usize, mode: usize, _flags: usize) -> AxResult<isize> {
    change_path_attr(dirfd, path_ptr, 0, memfs::AttrChange::Mode(mode as u32))
}

fn sys_fchmod(fd: usize, mode: usize) -> AxResult<isize> {
    change_fd_attr(fd, memfs::AttrChange::Mode(mode as u32), false)
}

fn sys_fchownat(dirfd: usize, path_ptr: usize, owner: usize, group: usize, flags: usize) -> AxResult<isize> {
    change_path_attr(dirfd, path_ptr, flags, memfs::AttrChange::Ownership { uid: owner as u32, gid: group as u32 })
}

fn sys_fchown(fd: usize, owner: usize, group: usize) -> AxResult<isize> {
    change_fd_attr(fd, memfs::AttrChange::Ownership { uid: owner as u32, gid: group as u32 }, false)
}

/// Compare against the current size under the backend's mutation lock. A file
/// already larger than the soft limit can still be left alone or shortened.
fn truncate_inode(fs: &memfs::FileSystem, path: &str, pinned: Option<&memfs::FileHandle>, length: usize, fat: Option<&crate::vfat::FatFile>)
    -> AxResult<isize>
{
    with_file_size_limit(|limit| {
        let check_growth = |size| {
            if length as u64 > size && length as u64 > limit.bytes {
                limit.exceeded.set(true);
                Err(LinuxError::EFBIG.into())
            } else { Ok(()) }
        };
        if let Some(file) = fat { file.truncate(length, check_growth) }
        else { fs.truncate_checked(path, pinned, length, check_growth) }
    })?;
    Ok(0)
}

/// sys_truncate: Truncate a file to a specified length.
fn sys_truncate(path_ptr: usize, length: usize) -> AxResult<isize> {
    if (length as isize) < 0 {
        return Err(AxError::InvalidInput);
    }
    let pcb = current_pcb();
    let path = {
        let guard = pcb.lock();
        read_user_string(&guard, path_ptr, 4096)?
    };
    let path = resolve_at(AT_FDCWD as usize, &path)?;
    let file = path.file_system.open_file(&path);
    let meta = match &file {
        Some(file) => file.metadata(),
        None => path.file_system.metadata(&path).ok_or(AxError::NotFound)?,
    };
    if meta.is_dir {
        return Err(AxError::IsADirectory);
    }
    if meta.mode & 0o170000 != S_IFREG { return Err(AxError::InvalidInput); }
    path.file_system.require_writable()?;
    if !meta.allows(&pcb.lock().model.cred, 2) { return Err(AxError::PermissionDenied); }
    let _write = file.as_ref().map(|inode| inode.acquire(memfs::FileUse::Write, false)).transpose()?;
    truncate_inode(&path.file_system, &path, file.as_ref(), length, None)
}

/// sys_ftruncate: Truncate a file to a specified length by fd.
fn sys_fallocate(fd: usize, mode: usize, offset: i64, len: i64) -> AxResult<isize> {
    const KEEP_SIZE: usize = 1;
    const PUNCH_HOLE: usize = 2;
    if offset < 0 || len <= 0 { return Err(AxError::InvalidInput); }
    let end = offset.checked_add(len).ok_or_else(|| AxError::from(LinuxError::EFBIG))? as usize;
    let entry = fd_entry_of(fd)?;
    if entry.flags & process::O_PATH != 0 || entry.flags & (O_WRONLY | O_RDWR) == 0 {
        return Err(AxError::BadFileDescriptor);
    }
    if mode == PUNCH_HOLE { return Err(LinuxError::EOPNOTSUPP.into()); }
    if mode & !(KEEP_SIZE | PUNCH_HOLE) != 0 { return Err(LinuxError::EOPNOTSUPP.into()); }
    if !matches!(entry.kind, FdKind::File) { return Err(LinuxError::ENODEV.into()); }
    entry.file_system.require_writable()?;
    let file = entry.file.as_ref().ok_or_else(|| AxError::from(LinuxError::EOPNOTSUPP))?;
    if mode & PUNCH_HOLE != 0 {
        file.punch_memfd(offset as usize, end)?;
        return Ok(0);
    }
    let keep_size = mode & KEEP_SIZE != 0;
    let (pid, limit) = {
        let pcb = current_pcb();
        let guard = pcb.lock();
        let limit = guard.model.rlimits.lock().get(crate::cred::RLIMIT_FSIZE).unwrap().cur;
        (guard.pid, limit)
    };
    let mut over_limit = false;
    let result = file.allocate_range(offset as usize, end, keep_size, |size| {
        if !keep_size && end as u64 > size && end as u64 > limit {
            over_limit = true;
            return Err(LinuxError::EFBIG.into());
        }
        Ok(())
    });
    if over_limit { crate::task::send_signal_to(pid, crate::task::SIGXFSZ); }
    result?;
    Ok(0)
}

fn sys_ftruncate(fd: usize, length: usize) -> AxResult<isize> {
    if (length as isize) < 0 {
        return Err(AxError::InvalidInput);
    }
    let pcb = current_pcb();
    let entry = {
        let guard = pcb.lock();
        let table = guard.fd_table.lock();
        if table.get_socket(fd).is_some() {
            return Err(AxError::InvalidInput);
        }
        table.get(fd).cloned().ok_or(AxError::BadFileDescriptor)?
    };
    if entry.flags & process::O_PATH != 0 {
        return Err(AxError::BadFileDescriptor);
    }
    if !matches!(entry.kind, FdKind::File) || entry.flags & (O_WRONLY | O_RDWR) == 0 {
        return Err(AxError::InvalidInput);
    }
    entry.file_system.require_writable()?;
    truncate_inode(&entry.file_system, &entry.path, entry.file.as_ref(), length,entry.fat_file.as_deref())
}

/// sys_fsync: Synchronize a file's in-core state with storage.
fn sys_fsync(fd: usize) -> AxResult<isize> {
    let entry = match fd_entry_of(fd) {
        Ok(entry) => entry,
        Err(error) if error == AxError::BadFileDescriptor => {
            crate::net::Socket::from_fd(fd)?;
            return Err(AxError::InvalidInput);
        }
        Err(error) => return Err(error),
    };
    if entry.flags & process::O_PATH != 0 {
        return Err(AxError::BadFileDescriptor);
    }
    match entry.kind {
        FdKind::File | FdKind::Dir => entry.file_system.sync()?,
        FdKind::Block(node) => node.device().ok_or(LinuxError::ENXIO)?.flush_fat()?,
        _ => return Err(AxError::InvalidInput),
    }
    Ok(0)
}

/// sys_fdatasync: Synchronize a file's data with storage.
fn sys_fdatasync(fd: usize) -> AxResult<isize> {
    // Same as fsync for our purposes
    sys_fsync(fd)
}

/// Synchronize the filesystem attached to the open descriptor.
fn sys_syncfs(fd: usize) -> AxResult<isize> {
    let entry = match fd_entry_of(fd) {
        Ok(entry) => entry,
        Err(error) if error == AxError::BadFileDescriptor => {
            // The separate network descriptor table represents sockfs.
            crate::net::Socket::from_fd(fd)?;
            return Ok(0);
        }
        Err(error) => return Err(error),
    };
    if entry.flags & process::O_PATH != 0 {
        return Err(AxError::BadFileDescriptor);
    }
    entry.file_system.sync()?;
    Ok(0)
}

/// sys_flock: Apply or remove an advisory lock on a file.
fn sys_flock(fd: usize, operation: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let pcb_guard = pcb.lock();
    let fd_table = pcb_guard.fd_table.lock();
    if fd_table.get(fd).is_some() {
        // Advisory locks are not enforced in our simplified fs
        // Always return success
        Ok(0)
    } else {
        Err(AxError::BadFileDescriptor)
    }
}

// ============================================================
// Time syscalls
// ============================================================

/// Return the current logical CPU and its NUMA node. The platform has one node.
fn sys_getcpu(cpu: usize, node: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let guard = pcb.lock();
    if cpu != 0 {
        write_user_bytes(&guard, cpu, &(axhal::percpu::this_cpu_id() as u32).to_le_bytes())?;
    }
    if node != 0 { write_user_bytes(&guard, node, &0u32.to_le_bytes())?; }
    Ok(0)
}

/// sys_gettimeofday: Get the current time of day.
fn sys_gettimeofday(tv: usize, tz: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let guard = pcb.lock();
    if tv != 0 {
        let time = axhal::time::wall_time();
        let mut buf = [0u8; 16];
        buf[..8].copy_from_slice(&time.as_secs().to_le_bytes());
        buf[8..].copy_from_slice(&(time.subsec_micros() as u64).to_le_bytes());
        write_user_bytes(&guard, tv, &buf)?;
    }
    // The guest's system timezone is UTC without daylight saving.
    if tz != 0 { write_user_bytes(&guard, tz, &[0; 8])?; }
    Ok(0)
}

fn read_timeval_duration(bytes: &[u8]) -> AxResult<core::time::Duration> {
    let seconds = i64::from_le_bytes(bytes[0..8].try_into().unwrap());
    let micros = i64::from_le_bytes(bytes[8..16].try_into().unwrap());
    if seconds < 0 || !(0..1_000_000).contains(&micros) {
        return Err(AxError::InvalidInput);
    }
    let total = (seconds as u64)
        .checked_mul(1_000_000)
        .and_then(|total| total.checked_add(micros as u64))
        .ok_or(AxError::InvalidInput)?;
    Ok(core::time::Duration::from_micros(total))
}

fn sys_itimer(which: usize, new_ptr: Option<usize>, old_ptr: usize) -> AxResult<isize> {
    use core::time::Duration;

    if which > 2 { return Err(AxError::InvalidInput); }
    if which != 0 { crate::task::flush_kernel_ticks(); }
    if new_ptr.is_none() && old_ptr == 0 {
        return Err(linux_err(LinuxError::EFAULT));
    }
    let pcb = current_pcb();
    let (tgid, group, aspace) = {
        let proc = pcb.lock();
        (proc.tgid, proc.thread_group.clone(), proc.aspace.clone())
    };
    let next = match new_ptr {
        None => None,
        Some(0) => Some((Duration::ZERO, Duration::ZERO)),
        Some(ptr) => {
            let bytes = crate::uaccess::copy_from_user(&aspace.lock(), ptr, 32)?;
            Some((
                read_timeval_duration(&bytes[..16])?,
                read_timeval_duration(&bytes[16..])?,
            ))
        }
    };
    let report = |interval: Duration, left: Duration| {
        if old_ptr == 0 {
            return Ok(());
        }
        let mut bytes = [0; 32];
        for (slot, value) in bytes.chunks_exact_mut(16).zip([interval, left]) {
            slot[..8].copy_from_slice(&value.as_secs().to_le_bytes());
            slot[8..].copy_from_slice(&u64::from(value.subsec_micros()).to_le_bytes());
        }
        crate::uaccess::copy_to_user(&mut aspace.lock(), old_ptr, &bytes)
    };
    if which == 0 {
        crate::timer::update_real_timer(tgid, &group, next, report)?;
    } else {
        let mut tg = group.lock();
        let timer = &mut tg.cpu_timers[which - 1];
        report(timer.interval, timer.left)?;
        if let Some((interval, left)) = next {
            // The accounting tick containing the syscall may include work done
            // before arming. Linux adds one tick to the first non-zero expiry.
            let left = if left.is_zero() { left } else {
                left.saturating_add(Duration::from_nanos(crate::timer::TICK_INTERVAL_NANOS))
            };
            *timer = crate::timer::CpuTimer { interval, left };
        }
    }
    Ok(0)
}

fn sys_syslog(action: i32, buf: usize, len: i32) -> AxResult<isize> {
    use axlog::kmsg;
    if !current_pcb().lock().model.cred.is_root() {
        return Err(linux_err(LinuxError::EPERM));
    }
    match action {
        0 | 1 => Ok(0), // CLOSE / OPEN
        3 | 4 => { // READ_ALL / READ_CLEAR
            if len < 0 || buf == 0 {
                return Err(AxError::InvalidInput);
            }
            let mut bytes = alloc::vec![0; (len as usize).min(kmsg::CAPACITY)];
            let (n, cursor) = kmsg::snapshot(&mut bytes);
            write_user_bytes(&current_pcb().lock(), buf, &bytes[..n])?;
            if action == 4 && len > 0 {
                kmsg::clear_until(cursor);
            }
            Ok(n as isize)
        }
        5 => {
            let (_, end) = kmsg::snapshot(&mut []);
            kmsg::clear_until(end);
            Ok(0)
        }
        10 => Ok(kmsg::CAPACITY as isize), // SIZE_BUFFER
        2 | 6..=9 => Err(AxError::Unsupported),
        _ => Err(AxError::InvalidInput),
    }
}

const CLOCK_REALTIME: usize = 0;
const CLOCK_MONOTONIC: usize = 1;
const CLOCK_PROCESS_CPUTIME_ID: usize = 2;
const CLOCK_THREAD_CPUTIME_ID: usize = 3;
const CLOCK_MONOTONIC_RAW: usize = 4;
const CLOCK_REALTIME_COARSE: usize = 5;
const CLOCK_MONOTONIC_COARSE: usize = 6;
const CLOCK_BOOTTIME: usize = 7;
const CLOCK_TAI: usize = 11;

fn clock_now(clockid: usize) -> AxResult<axhal::time::TimeValue> {
    match clockid {
        CLOCK_REALTIME | CLOCK_TAI => Ok(axhal::time::wall_time()),
        CLOCK_REALTIME_COARSE | CLOCK_MONOTONIC_COARSE => {
            let now = if clockid == CLOCK_REALTIME_COARSE {
                axhal::time::wall_time()
            } else {
                axhal::time::monotonic_time()
            };
            let tick = crate::timer::TICK_INTERVAL_NANOS as u32;
            Ok(core::time::Duration::new(now.as_secs(), now.subsec_nanos() / tick * tick))
        }
        CLOCK_PROCESS_CPUTIME_ID | CLOCK_THREAD_CPUTIME_ID => {
            let ticks = if clockid == CLOCK_PROCESS_CPUTIME_ID {
                let (user, system, _, _) = crate::task::group_cpu_times(current_tgid());
                user.saturating_add(system)
            } else {
                let pcb = current_pcb();
                let thread = pcb.lock();
                thread.model.utime_ticks.saturating_add(thread.model.stime_ticks)
            };
            let hz = crate::config::TICKS_PER_SEC as u64;
            Ok(core::time::Duration::new(
                ticks / hz,
                ((ticks % hz) * 1_000_000_000 / hz) as u32,
            ))
        }
        CLOCK_MONOTONIC | CLOCK_MONOTONIC_RAW | CLOCK_BOOTTIME => {
            Ok(axhal::time::monotonic_time())
        }
        _ => Err(AxError::InvalidInput),
    }
}

/// sys_clock_gettime: Get clock time.
fn sys_clock_gettime(clockid: usize, tp_ptr: usize) -> AxResult<isize> {
    let time = clock_now(clockid)?;
    let pcb = current_pcb();
    let guard = pcb.lock();
    let mut buf = [0u8; 16];
    buf[0..8].copy_from_slice(&(time.as_secs() as i64).to_le_bytes());
    buf[8..16].copy_from_slice(&(time.subsec_nanos() as i64).to_le_bytes());
    write_user_bytes(&guard, tp_ptr, &buf)?;
    Ok(0)
}

fn sys_clock_getres(clockid: usize, tp_ptr: usize) -> AxResult<isize> {
    clock_now(clockid)?;
    if tp_ptr == 0 {
        return Ok(0);
    }
    let pcb = current_pcb();
    let guard = pcb.lock();
    let mut buf = [0u8; 16];
    let resolution_ns = match clockid {
        CLOCK_PROCESS_CPUTIME_ID | CLOCK_THREAD_CPUTIME_ID => {
            1_000_000_000i64 / crate::config::TICKS_PER_SEC as i64
        }
        CLOCK_MONOTONIC_COARSE | CLOCK_REALTIME_COARSE => crate::timer::TICK_INTERVAL_NANOS as i64,
        _ => 1_000,
    };
    buf[8..16].copy_from_slice(&resolution_ns.to_le_bytes());
    write_user_bytes(&guard, tp_ptr, &buf)?;
    Ok(0)
}

pub(crate) fn read_timespec(ptr: usize) -> AxResult<core::time::Duration> {
    let pcb = current_pcb();
    let guard = pcb.lock();
    let mut raw = [0u8; 16];
    crate::uaccess::check_user_range(ptr, raw.len())?;
    let mut aspace = guard.aspace.lock();
    let start = VirtAddr::from_usize(ptr);
    prepare_user_buffer(&mut aspace, start, raw.len(), MappingFlags::READ)?;
    aspace.read(start, &mut raw)?;
    let secs = i64::from_le_bytes(raw[..8].try_into().unwrap());
    let nsecs = i64::from_le_bytes(raw[8..].try_into().unwrap());
    if secs < 0 || !(0..1_000_000_000).contains(&nsecs) {
        return Err(AxError::InvalidInput);
    }
    Ok(core::time::Duration::new(secs as u64, nsecs as u32))
}

fn interruptible_sleep(deadline: core::time::Duration, rem_ptr: usize) -> AxResult<isize> {
    if deadline <= axhal::time::monotonic_time() { return Ok(0); }
    let pcb = current_pcb();
    let (signals, wait, mut check_signal) = {
        let p = pcb.lock();
        let signals = p.pending_signals.clone();
        let mut state = signals.lock();
        let wait = state.timed_sleep.get_or_insert_with(|| process::IoSleep {
            queue: Arc::new(axtask::WaitQueue::new()),
            task: p.model.task_ref.clone(),
            interrupted: Arc::new(core::sync::atomic::AtomicBool::new(false)),
        }).clone();
        wait.interrupted.store(false, Ordering::Release);
        state.io_sleep = Some(wait.clone());
        let needs_check = !state.is_empty() || matches!(p.state, ProcessState::Stopped | ProcessState::Traced)
            || p.thread_group.lock().exit_requested().is_some();
        drop(state);
        (signals, wait, needs_check)
    };
    let wall_deadline = deadline.saturating_add(core::time::Duration::from_nanos(axhal::time::epochoffset_nanos()));
    let result = loop {
        if check_signal {
            wait.interrupted.store(false, Ordering::Release);
            crate::task::stop_self_if_requested();
            if crate::task::has_interrupting_signal() || crate::task::pending_group_exit_code().is_some() {
                let left = deadline.saturating_sub(axhal::time::monotonic_time());
                if left.is_zero() { break Ok(0); }
                if rem_ptr != 0 {
                    let mut value = [0;16];
                    value[..8].copy_from_slice(&left.as_secs().to_le_bytes());
                    value[8..].copy_from_slice(&u64::from(left.subsec_nanos()).to_le_bytes());
                    if let Err(error) = write_user_bytes(&pcb.lock(), rem_ptr, &value) { break Err(error); }
                }
                break Err(linux_err(LinuxError::EINTR));
            }
        }
        let timed_out = wait.queue.wait_deadline_if(wall_deadline, || !wait.interrupted.load(Ordering::Acquire));
        if timed_out == Some(true) { break Ok(0); }
        check_signal = true;
    };
    signals.lock().io_sleep = None;
    result
}

fn sys_clock_nanosleep(
    clockid: usize,
    flags: usize,
    req_ptr: usize,
    rem_ptr: usize,
) -> AxResult<isize> {
    const TIMER_ABSTIME: usize = 1;
    // Linux uses bit zero for absolute deadlines on these clocks and ignores
    // the other flag bits. Recognized clocks without nanosleep reject before
    // dereferencing the requested timespec.
    let clockid = clockid as u32 as usize;
    match clockid {
        CLOCK_REALTIME | CLOCK_MONOTONIC | CLOCK_BOOTTIME | CLOCK_TAI => {}
        CLOCK_THREAD_CPUTIME_ID | CLOCK_MONOTONIC_RAW | CLOCK_REALTIME_COARSE | CLOCK_MONOTONIC_COARSE => {
            return Err(AxError::OperationNotSupported);
        }
        _ => return Err(AxError::InvalidInput),
    }

    let requested = read_timespec(req_ptr)?;
    let now = axhal::time::monotonic_time();
    let absolute = flags & TIMER_ABSTIME != 0;
    let deadline = if absolute && matches!(clockid, CLOCK_MONOTONIC | CLOCK_BOOTTIME) {
        requested
    } else if absolute {
        now.saturating_add(requested.saturating_sub(clock_now(clockid)?))
    } else {
        now.saturating_add(requested)
    };
    // Absolute sleeps leave the user's remaining-time storage untouched.
    interruptible_sleep(deadline, if absolute {0} else {rem_ptr})
}

fn sys_nanosleep(req_ptr: usize, rem_ptr: usize) -> AxResult<isize> {
    let duration = read_timespec(req_ptr)?;
    interruptible_sleep(axhal::time::monotonic_time().saturating_add(duration), rem_ptr)
}

// ============================================================
// Scheduling syscalls
// ============================================================

/// sys_yield: Yield the CPU.
fn sys_yield() -> AxResult<isize> {
    axtask::yield_now();
    Ok(0)
}

// ============================================================
// Other syscalls
// ============================================================

/// sys_uname: Return system information.
fn sys_uname(buf_ptr: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let pcb_guard = pcb.lock();
    // struct utsname is 65 bytes * 6 fields = 390 bytes
    let mut buf = [0u8; 390];
    // sysname
    let sysname = b"Linux\0";
    buf[0..sysname.len()].copy_from_slice(sysname);
    {
        let names = pcb_guard.model.uts.lock();
        buf[65..130].copy_from_slice(&names.nodename);
        buf[325..390].copy_from_slice(&names.domainname);
    }
    // release
    let release = crate::config::KERNEL_RELEASE.as_bytes();
    buf[130..130 + release.len()].copy_from_slice(release);
    // version
    let version = b"ArceOS oscomp-runner\0";
    buf[195..195 + version.len()].copy_from_slice(version);
    // machine
    #[cfg(target_arch = "riscv64")]
    let machine = b"riscv64\0";
    #[cfg(target_arch = "loongarch64")]
    let machine = b"loongarch64\0";
    #[cfg(not(any(target_arch = "riscv64", target_arch = "loongarch64")))] // arch-identity-ok: uname.machine
    let machine = b"unknown\0";
    buf[260..260 + machine.len()].copy_from_slice(machine);
    crate::uaccess::copy_to_user(&mut pcb_guard.aspace.lock(), buf_ptr, &buf)?;
    Ok(0)
}

fn sys_set_uts_name(ptr: usize, len: usize, domain: bool) -> AxResult<isize> {
    let pcb = current_pcb();
    let guard = pcb.lock();
    if !guard.model.cred.is_root() { return Err(linux_err(LinuxError::EPERM)); }
    if len > 64 { return Err(AxError::InvalidInput); }
    let mut name = [0; 65];
    if len != 0 { name[..len].copy_from_slice(&read_user_vec(&guard, ptr, len)?); }
    let mut names = guard.model.uts.lock();
    if domain { names.domainname = name; } else { names.nodename = name; }
    Ok(0)
}

/// sys_set_tid_address: Set the `clear_child_tid` pointer of the calling thread.
///
/// 阶段 6：the kernel only *remembers* the address here. When this thread exits
/// it stores `0` through it and issues a futex wake, which is the handshake
/// `pthread_join()` blocks on (Linux: `mm_release()` ->
/// `exit_clear_child_tid()`). `pthread_create()` normally sets the same address
/// through `clone(CLONE_CHILD_CLEARTID)`, `set_tid_address()` is what a
/// single-threaded program (and glibc's initial thread) uses.
///
/// 阶段 5：the return value is the caller's TID (`gettid()`), not the PID.
fn sys_set_tid_address(tidptr: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let (tid, prev) = {
        let mut guard = pcb.lock();
        let prev = guard.clear_child_tid;
        guard.clear_child_tid = tidptr;
        (guard.pid, prev)
    };
    crate::trace_log!(
        "set_tid_address: tid{} clear_child_tid {:#x} -> {:#x}",
        tid, prev, tidptr
    );
    Ok(tid as isize)
}

/// sys_prctl: Only the operations with meaningful local semantics are accepted.
fn sys_prctl(option: usize, arg2: usize, _arg3: usize, _arg4: usize) -> AxResult<isize> {
    const PR_SET_PDEATHSIG: usize = 1;
    const PR_GET_PDEATHSIG: usize = 2;
    const PR_GET_DUMPABLE: usize = 3;
    const PR_SET_DUMPABLE: usize = 4;
    const PR_GET_KEEPCAPS: usize = 7;
    const PR_SET_KEEPCAPS: usize = 8;
    const PR_GET_TIMING: usize = 13;
    const PR_SET_TIMING: usize = 14;
    const PR_SET_NAME: usize = 15;
    const PR_GET_NAME: usize = 16;
    const PR_SET_SECCOMP: usize = 22;
    const PR_CAPBSET_READ: usize = 23;
    const PR_CAPBSET_DROP: usize = 24;
    const PR_GET_SECUREBITS: usize = 27;
    const PR_SET_SECUREBITS: usize = 28;
    const PR_SET_TIMERSLACK: usize = 29;
    const PR_GET_TIMERSLACK: usize = 30;
    const PR_SET_CHILD_SUBREAPER: usize = 36;
    const PR_GET_CHILD_SUBREAPER: usize = 37;

    match option {
        PR_SET_PDEATHSIG => {
            if arg2 > process::MAX_SIGNUM { return Err(AxError::InvalidInput); }
            let pcb = current_pcb();
            let mut guard = pcb.lock();
            guard.model.pdeath_signal = arg2;
            Ok(0)
        }
        PR_GET_PDEATHSIG => {
            let pcb = current_pcb();
            let guard = pcb.lock();
            let v = guard.model.pdeath_signal as u32;
            write_user_u32(&guard, arg2, v)?;
            Ok(0)
        }
        PR_SET_DUMPABLE => {
            let pcb = current_pcb();
            let mut guard = pcb.lock();
            if cfg!(target_arch = "riscv64") && arg2 > 1 { return Err(AxError::InvalidInput); }
            guard.model.dumpable.store(arg2 != 0, Ordering::Release);
            Ok(0)
        }
        PR_GET_DUMPABLE => {
            let pcb = current_pcb();
            let guard = pcb.lock();
            Ok(if guard.model.dumpable.load(Ordering::Acquire) { 1 } else { 0 })
        }
        PR_GET_TIMING => Ok(0),
        PR_SET_TIMING if arg2 == 0 => Ok(0),
        PR_SET_NAME => {
            let pcb = current_pcb();
            let mut guard = pcb.lock();
            let mut name = [0; process::TASK_COMM_LEN];
            {
                let mut space = guard.aspace.lock();
                let end = name.len() - 1;
                let mut pos = 0;
                while pos < end {
                    let pointer = arg2.checked_add(pos).ok_or(AxError::BadAddress)?;
                    let size = (end - pos).min(PAGE_SIZE_4K - (pointer % PAGE_SIZE_4K));
                    crate::uaccess::check_user_range(pointer, size)?;
                    let start = VirtAddr::from_usize(pointer);
                    prepare_user_buffer(&mut space, start, size, MappingFlags::READ)?;
                    let chunk = &mut name[pos..pos + size];
                    space.read(start, chunk)?;
                    if let Some(nul) = chunk.iter().position(|&byte| byte == 0) {
                        chunk[nul..].fill(0);
                        break;
                    }
                    pos += size;
                }
            }
            guard.model.task_comm = Some(name);
            Ok(0)
        }
        PR_GET_NAME => {
            let pcb = current_pcb();
            let guard = pcb.lock();
            write_user_bytes(&guard, arg2, &guard.task_comm())?;
            Ok(0)
        }
        PR_SET_TIMERSLACK => {
            let pcb = current_pcb();
            let mut guard = pcb.lock();
            let policy = guard.model.scheduling.policy as usize;
            if !matches!(policy, SCHED_FIFO | SCHED_RR | SCHED_DEADLINE) {
                guard.model.timer_slack_ns = if arg2 == 0 { guard.model.default_timer_slack_ns } else { arg2 };
            }
            Ok(0)
        }
        PR_GET_TIMERSLACK => Ok(current_pcb().lock().model.timer_slack_ns as isize),
        PR_SET_CHILD_SUBREAPER => {
            current_pcb().lock().thread_group.lock().subreaper = arg2 != 0;
            Ok(0)
        }
        PR_GET_CHILD_SUBREAPER => {
            let pcb = current_pcb();
            let guard = pcb.lock();
            let enabled = guard.thread_group.lock().subreaper;
            write_user_u32(&guard, arg2, u32::from(enabled))?;
            Ok(0)
        }
        // 维度六：seccomp 不做，明确拒绝而不是假装成功。
        PR_SET_SECCOMP => Err(linux_err(LinuxError::EPERM)),
        PR_CAPBSET_READ => {
            let caps = current_pcb().lock().model.cred.capabilities;
            Ok(caps.read_bounding(arg2).map_err(linux_err)? as isize)
        }
        PR_CAPBSET_DROP => {
            current_pcb().lock().model.cred.capabilities.drop_bounding(arg2).map_err(linux_err)?;
            Ok(0)
        }
        PR_GET_SECUREBITS => Ok(current_pcb().lock().model.cred.capabilities.securebits() as isize),
        PR_SET_SECUREBITS => {
            current_pcb().lock().model.cred.capabilities.set_securebits(arg2).map_err(linux_err)?;
            Ok(0)
        }
        PR_GET_KEEPCAPS => Ok(current_pcb().lock().model.cred.capabilities.keep_caps() as isize),
        PR_SET_KEEPCAPS => {
            current_pcb().lock().model.cred.capabilities.set_keep_caps(arg2).map_err(linux_err)?;
            Ok(0)
        }
        _ => Err(AxError::InvalidInput),
    }
}

/// sys_prlimit64: 真实读写 `model.rlimits`。
///
/// 维度三的历史缺口是"rlimit 只读假值"：`getrlimit` 报一个数、实际不生效。
/// 现在限制落在 PCB 的 `model.rlimits` 上，并且真的参与判定：
///
/// * `RLIMIT_NOFILE` → `FdTable::alloc_entry` 返回 `EMFILE`；
/// * `RLIMIT_NPROC` → `fork`/`clone` 返回 `EAGAIN`；
/// * `RLIMIT_STACK`  → `execve` 用它决定用户栈大小。
fn sys_prlimit64(pid: usize, resource: usize, new_limit: usize, old_limit: usize) -> AxResult<isize> {
    let target = if pid == 0 {
        current_pcb()
    } else {
        process::process_manager()
            .lock()
            .get(pid)
            .ok_or(AxError::NoSuchProcess)?
    };
    let guard = target.lock();
    let mut limits = guard.model.rlimits.lock();
    let old = limits.get(resource)
        .ok_or(AxError::InvalidInput)?;

    if old_limit != 0 {
        let mut raw = [0u8; 16];
        raw[0..8].copy_from_slice(&old.cur.to_le_bytes());
        raw[8..16].copy_from_slice(&old.max.to_le_bytes());
        write_user_bytes(&guard, old_limit, &raw)?;
    }

    if new_limit != 0 {
        let raw = read_user_vec(&guard, new_limit, 16)?;
        let cur = u64::from_le_bytes(raw[0..8].try_into().unwrap());
        let max = u64::from_le_bytes(raw[8..16].try_into().unwrap());
        let is_root = guard.model.cred.is_root();
        if max == old.max && cur <= old.max {
            // 只降软限制：任何进程都能做。
            if !limits.set_cur(resource, cur) {
                return Err(AxError::InvalidInput);
            }
        } else if limits.set(resource, crate::cred::Rlimit::new(cur, max), is_root)
            .is_err()
        {
            return Err(linux_err(LinuxError::EPERM));
        }
        axlog::debug!(
            "prlimit64: pid {} resource {} -> cur={} max={}",
            guard.pid, resource, cur, max
        );
    }
    Ok(0)
}

fn sys_times(buf_ptr: usize) -> AxResult<isize> {
    // 维度三：不再是全 0 —— 时间来自 trap 路径的 tick 记账（100 Hz）。
    let (utime, stime, cutime, cstime) = crate::task::group_cpu_times(current_tgid());
    if buf_ptr != 0 {
        let pcb = current_pcb();
        let guard = pcb.lock();
        let mut raw = [0u8; 32];
        raw[0..8].copy_from_slice(&utime.to_le_bytes());
        raw[8..16].copy_from_slice(&stime.to_le_bytes());
        raw[16..24].copy_from_slice(&cutime.to_le_bytes());
        raw[24..32].copy_from_slice(&cstime.to_le_bytes());
        write_user_bytes(&guard, buf_ptr, &raw)?;
    }
    // 返回值是自开机以来的 tick 数，用户态用它作为时间基数。
    let elapsed = axhal::time::monotonic_time().as_secs() * 100;
    Ok(elapsed as isize)
}

fn sys_getrusage(who: usize, buf_ptr: usize) -> AxResult<isize> {
    // RUSAGE_SELF = 0，RUSAGE_CHILDREN = -1。
    let (utime, stime) = if who == 0 {
        let (u, s, _, _) = crate::task::group_cpu_times(current_tgid());
        (u, s)
    } else if who == (-1isize) as usize {
        let (_, _, u, s) = crate::task::group_cpu_times(current_tgid());
        (u, s)
    } else {
        return Err(AxError::InvalidInput);
    };
    let tv = |ticks: u64| {
        let mut b = [0u8; 16];
        b[0..8].copy_from_slice(&(ticks / 100).to_le_bytes());
        b[8..16].copy_from_slice(&((ticks % 100) * 10_000).to_le_bytes());
        b
    };
    let pcb = current_pcb();
    let guard = pcb.lock();
    let mut buf = [0u8; 144];
    buf[0..16].copy_from_slice(&tv(utime)); // ru_utime
    buf[16..32].copy_from_slice(&tv(stime)); // ru_stime
    let used = axalloc::global_allocator().used_bytes() as i64 / 1024;
    buf[32..40].copy_from_slice(&used.to_le_bytes()); // ru_maxrss
    write_user_bytes(&guard, buf_ptr, &buf)?;
    Ok(0)
}
fn sys_sysinfo(buf_ptr: usize) -> AxResult<isize> {
    let procs = process::process_manager().lock().count() as u16;
    let pcb = current_pcb();
    let guard = pcb.lock();
    let (total, free) = axalloc::global_allocator().managed_memory();
    let mut buf = [0u8; 112];
    let uptime = axhal::time::monotonic_time().as_secs() as i64;
    buf[0..8].copy_from_slice(&uptime.to_le_bytes());
    buf[32..40].copy_from_slice(&(total as u64).to_le_bytes()); // totalram
    buf[40..48].copy_from_slice(&(free as u64).to_le_bytes()); // freeram
    buf[80..82].copy_from_slice(&procs.to_le_bytes());
    buf[104..108].copy_from_slice(&1u32.to_le_bytes()); // mem_unit
    write_user_bytes(&guard, buf_ptr, &buf)?;
    Ok(0)
}

// Native LP64 ABI: list.next, futex_offset, and list_op_pending.
const ROBUST_LIST_HEAD_SIZE: usize = 3 * core::mem::size_of::<u64>();

fn sys_set_robust_list(head: usize, len: usize) -> AxResult<isize> {
    if len != ROBUST_LIST_HEAD_SIZE {
        return Err(AxError::InvalidInput);
    }
    // Registration stores the pointer without reading the userspace list.
    current_pcb().lock().robust_list_head = head;
    Ok(0)
}

pub(crate) fn write_tid(aspace: &mut AddrSpace, addr: usize, tid: u32) -> AxResult {
    crate::uaccess::check_user_range(addr, 4)?;
    let va = VirtAddr::from_usize(addr);
    prepare_user_buffer(aspace, va, 4, MappingFlags::WRITE)?;
    aspace.write(va, &tid.to_ne_bytes())?;
    Ok(())
}

fn sys_get_robust_list(tid: i32, head_ptr: usize, len_ptr: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let (self_tid, tgid, reader, own_head) = {
        let guard = pcb.lock();
        (guard.pid, guard.tgid, guard.model.cred.clone(), guard.robust_list_head)
    };
    let head = if tid == 0 || tid as usize == self_tid { own_head } else {
        let target = process::process_manager().lock().get(tid as usize).ok_or(LinuxError::ESRCH)?;
        let target = target.lock();
        let owner = &target.model.cred;
        if target.tgid != tgid && !reader.is_root() && !(target.model.dumpable.load(Ordering::Acquire)
            && [owner.uid, owner.euid, owner.suid].iter().all(|id| *id == reader.uid)
            && [owner.gid, owner.egid, owner.sgid].iter().all(|id| *id == reader.gid)) {
            return Err(linux_err(LinuxError::EPERM));
        }
        target.robust_list_head
    };
    let guard = pcb.lock();
    // Linux publishes the size before the head, including for aliased outputs.
    write_user_bytes(
        &guard,
        len_ptr,
        &(ROBUST_LIST_HEAD_SIZE as u64).to_le_bytes(),
    )
    .map_err(|_| AxError::BadAddress)?;
    write_user_bytes(
        &guard,
        head_ptr,
        &(head as u64).to_le_bytes(),
    )
    .map_err(|_| AxError::BadAddress)?;
    Ok(0)
}

/// Private futexes belong to a memory map. A process-shared futex in a
/// shared mapping belongs to the backing object, regardless of virtual address.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum FutexKey {
    Private(usize, usize),
    Shared(usize, usize),
}

struct FutexQueue {
    queue: axtask::WaitQueue,
    wake_sequence: AtomicUsize,
    // A mapping may be unmapped while a task is asleep. Keep its object
    // identity live until the last user of this queue releases it.
    _backing: Option<Arc<axmm::SharedPages>>,
}

static FUTEX_QUEUES: Mutex<BTreeMap<FutexKey, Weak<FutexQueue>>> = Mutex::new(BTreeMap::new());

fn futex_queue(
    aspace: &Arc<Mutex<AddrSpace>>,
    addr: usize,
    private: bool,
    create: bool,
) -> Option<Arc<FutexQueue>> {
    let shared = if private { None } else { aspace.lock().shared_location(addr.into()) };
    let key = match &shared {
        Some((object, offset)) => FutexKey::Shared(Arc::as_ptr(object) as usize, *offset),
        None => FutexKey::Private(Arc::as_ptr(aspace) as usize, addr),
    };
    let mut map = FUTEX_QUEUES.lock();
    if let Some(queue) = map.get(&key).and_then(Weak::upgrade) {
        return Some(queue);
    }
    if !create {
        return None;
    }
    map.retain(|_, queue| queue.strong_count() != 0);
    let queue = Arc::new(FutexQueue {
        queue: axtask::WaitQueue::new(),
        wake_sequence: AtomicUsize::new(0),
        _backing: shared.map(|(object, _)| object),
    });
    map.insert(key, Arc::downgrade(&queue));
    Some(queue)
}

/// Read the 32-bit futex word that sits at `addr` in `aspace`.
fn read_futex_word(aspace: &Arc<Mutex<AddrSpace>>, addr: usize) -> AxResult<u32> {
    // `addr` is a user pointer handed to `futex(2)`; validate it before the
    // page-table walk so a wrapped range cannot panic inside `axmm`.
    let raw = crate::uaccess::copy_from_user(&aspace.lock(), addr, 4)
        .map_err(|_| AxError::BadAddress)?;
    Ok(u32::from_le_bytes(raw[..4].try_into().unwrap()))
}

/// Wake up to `count` tasks waiting on the futex word at `addr` and report how
/// many were actually woken (`usize::MAX` = all of them).
///
/// 阶段 6：this is the waker half of the `clear_child_tid` handshake, so the
/// thread exit hook ([`crate::task::clear_child_tid`]) calls it as well as
/// `FUTEX_WAKE` itself. It never blocks and holds no lock on return.
pub(crate) fn futex_wake(aspace: &Arc<Mutex<AddrSpace>>, addr: usize, count: usize) -> usize {
    wake_futex_queue(aspace, addr, count, false)
}

fn wake_futex_queue(aspace: &Arc<Mutex<AddrSpace>>, addr: usize, count: usize, private: bool) -> usize {
    if count == 0 {
        return 0;
    }
    let Some(slot) = futex_queue(aspace, addr, private, false) else { return 0 };
    slot.wake_sequence.fetch_add(1, Ordering::Release);
    let mut woken = 0;
    while woken < count {
        if !slot.queue.notify_one(true) {
            break;
        }
        woken += 1;
    }
    woken
}

/// sys_futex: the wait/wake pair the pthread runtime needs.
///
/// WAIT checks the futex word before queueing and returns after a counted wake.
/// WAIT takes a relative monotonic timeout. WAIT_BITSET accepts an absolute
/// deadline on CLOCK_MONOTONIC or CLOCK_REALTIME. WAKE ignores the timeout.
fn sys_futex(uaddr: usize, op: usize, val: usize, timeout_ptr: usize) -> AxResult<isize> {
    const FUTEX_WAIT: usize = 0;
    const FUTEX_WAKE: usize = 1;
    const FUTEX_WAIT_BITSET: usize = 9;
    const FUTEX_WAKE_BITSET: usize = 10;
    const FUTEX_PRIVATE_FLAG: usize = 128;
    let cmd = op & 0x7f;

    if !matches!(cmd, FUTEX_WAIT | FUTEX_WAIT_BITSET | FUTEX_WAKE | FUTEX_WAKE_BITSET) {
        return Err(AxError::OperationNotSupported);
    }
    if uaddr % core::mem::align_of::<u32>() != 0 {
        return Err(AxError::InvalidInput);
    }
    crate::uaccess::check_user_range(uaddr, core::mem::size_of::<u32>())?;
    let aspace = current_pcb().lock().aspace.clone();
    if !aspace.lock().can_access_range(uaddr.into(), 4, MappingFlags::USER | MappingFlags::READ) {
        return Err(AxError::BadAddress);
    }
    let private = op & FUTEX_PRIVATE_FLAG != 0;
    if matches!(cmd, FUTEX_WAKE | FUTEX_WAKE_BITSET) {
        return Ok(wake_futex_queue(&aspace, uaddr, val, private) as isize);
    }

    const FUTEX_CLOCK_REALTIME: usize = 256;
    let clock = if cmd == FUTEX_WAIT_BITSET && op & FUTEX_CLOCK_REALTIME != 0 {
        CLOCK_REALTIME
    } else {
        CLOCK_MONOTONIC
    };
    let deadline = if timeout_ptr == 0 {
        None
    } else {
        let value = read_timespec(timeout_ptr)?;
        Some(if cmd == FUTEX_WAIT {
            axhal::time::monotonic_time().saturating_add(value)
        } else {
            value
        })
    };
    let slot = futex_queue(&aspace, uaddr, private, true).ok_or(AxError::BadState)?;
    let interval = core::time::Duration::from_millis(50);
    loop {
        if crate::task::pending_group_exit_code().is_some() || crate::task::has_interrupting_signal() {
            return Err(linux_err(LinuxError::EINTR));
        }
        let sequence = slot.wake_sequence.load(Ordering::Acquire);
        if read_futex_word(&aspace, uaddr)? != val as u32 {
            return Err(AxError::WouldBlock);
        }
        let wait = if let Some(end) = deadline {
            let remaining = end.saturating_sub(clock_now(clock)?);
            if remaining.is_zero() {
                return Err(linux_err(LinuxError::ETIMEDOUT));
            }
            interval.min(remaining)
        } else {
            interval
        };
        // The internal retry also lets a running sibling's exit_group
        // request cancel a futex wait which would otherwise be indefinite.
        if slot.queue.wait_timeout_if(wait, || {
            slot.wake_sequence.load(Ordering::Acquire) == sequence
        }) == Some(false) {
            return Ok(0);
        }
    }
}

fn check_affinity_target(pid: usize) -> AxResult<()> {
    if pid == 0 || pid == crate::task::current_tid() {
        return Ok(());
    }
    if pid > i32::MAX as usize || process::process_manager().lock().get(pid).is_none() {
        return Err(AxError::NoSuchProcess);
    }
    // The scheduler exposes affinity changes for the calling task.
    Err(AxError::OperationNotSupported)
}

fn sys_setaffinity(pid: usize, cpusetsize: usize, mask_ptr: usize) -> AxResult<isize> {
    check_affinity_target(pid)?;
    if cpusetsize == 0 {
        return Err(AxError::InvalidInput);
    }

    let cpus = axhal::cpu_num();
    let mask_capacity = cpus.div_ceil(usize::BITS as usize) * core::mem::size_of::<usize>();
    let requested = {
        let pcb = current_pcb();
        let guard = pcb.lock();
        read_user_vec(&guard, mask_ptr, cpusetsize.min(mask_capacity))?
    };
    let mut allowed = axtask::AxCpuMask::new();
    // Intersect with online CPUs before calling the scheduler, since an
    // unavailable CPU must not become a migration destination.
    for cpu in 0..cpus.min(requested.len() * 8) {
        if requested[cpu / 8] & (1 << (cpu % 8)) != 0 {
            allowed.set(cpu, true);
        }
    }
    if !axtask::set_current_affinity(allowed) {
        return Err(AxError::InvalidInput);
    }
    Ok(0)
}

fn sys_getaffinity(pid: usize, cpusetsize: usize, mask_ptr: usize) -> AxResult<isize> {
    check_affinity_target(pid)?;
    let cpus = axhal::cpu_num();
    let bytes = cpus.div_ceil(8);
    // Preserve zero padding for callers that provide a larger cpu_set_t.
    if cpusetsize < bytes || cpusetsize > 0x10000 {
        return Err(AxError::InvalidInput);
    }
    let allowed = axtask::current().cpumask();
    let mut mask = alloc::vec![0u8; cpusetsize];
    for cpu in 0..cpus {
        if allowed.get(cpu) {
            mask[cpu / 8] |= 1 << (cpu % 8);
        }
    }
    let pcb = current_pcb();
    let guard = pcb.lock();
    write_user_bytes(&guard, mask_ptr, &mask)?;
    Ok(bytes as isize)
}

// ============================================================
// Scheduling policy / parameter syscalls
// ============================================================

const SCHED_OTHER: usize = 0;
const SCHED_FIFO: usize = 1;
const SCHED_RR: usize = 2;
const SCHED_BATCH: usize = 3;
const SCHED_IDLE: usize = 5;
const SCHED_DEADLINE: usize = 6;
/// Highest real-time priority (`sched_get_priority_max(SCHED_FIFO)`).
const SCHED_RT_PRIORITY_MAX: usize = 99;

fn sched_policy_valid(policy: usize) -> bool {
    matches!(
        policy,
        SCHED_OTHER | SCHED_FIFO | SCHED_RR | SCHED_BATCH | SCHED_IDLE | SCHED_DEADLINE
    )
}

/// Priority bounds of `policy` (Linux: 1..=99 for real-time policies, 0 for
/// everything else).
fn sched_priority_bounds(policy: usize) -> (usize, usize) {
    match policy {
        SCHED_FIFO | SCHED_RR => (1, SCHED_RT_PRIORITY_MAX),
        _ => (0, 0),
    }
}

/// Reads `struct sched_param { int sched_priority; }` from user memory.
fn read_sched_param(param_ptr: usize) -> AxResult<usize> {
    if param_ptr == 0 {
        return Err(AxError::InvalidInput);
    }
    let pcb = current_pcb();
    let guard = pcb.lock();
    let buf = read_user_vec(&guard, param_ptr, 4)?;
    let priority = i32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
    usize::try_from(priority).map_err(|_| AxError::InvalidInput)
}

/// Writes `struct sched_param { int sched_priority; }` to user memory.
fn write_sched_param(param_ptr: usize, priority: usize) -> AxResult<()> {
    if param_ptr == 0 {
        return Err(AxError::InvalidInput);
    }
    let pcb = current_pcb();
    let guard = pcb.lock();
    write_user_bytes(&guard, param_ptr, &(priority as i32).to_le_bytes())
}

fn priority_targets(which: usize, who: usize) -> AxResult<Vec<Arc<Mutex<ProcessControlBlock>>>> {
    if which > 2 { return Err(AxError::InvalidInput); }
    let current = current_pcb();
    if which == 0 {
        let target = if who == 0 { current } else {
            process::process_manager().lock().get(who)
                .ok_or_else(|| linux_err(LinuxError::ESRCH))?
        };
        return Ok(alloc::vec![target]);
    }
    let id = if who != 0 { who } else {
        let caller = current.lock();
        if which == 1 { caller.thread_group.lock().pgid } else { caller.model.cred.uid as usize }
    };
    let mut tasks = process::process_manager().lock().task_snapshot();
    tasks.retain(|pcb| {
        let p = pcb.lock();
        if which == 1 { p.thread_group.lock().pgid == id } else { p.model.cred.uid as usize == id }
    });
    if tasks.is_empty() { return Err(linux_err(LinuxError::ESRCH)); }
    Ok(tasks)
}

const RESET_ON_FORK: usize = 0x4000_0000;

fn scheduling_target(pid: usize) -> AxResult<Arc<axstd::sync::Mutex<ProcessControlBlock>>> {
    match pid as i32 {
        value if value < 0 => Err(AxError::InvalidInput),
        0 => Ok(current_pcb()),
        tid => process::process_manager().lock().get(tid as usize)
            .ok_or_else(|| linux_err(LinuxError::ESRCH)),
    }
}

fn update_schedule(pid: usize, policy: Option<usize>, param_ptr: usize) -> AxResult<isize> {
    if (pid as i32) < 0 || param_ptr == 0 { return Err(AxError::InvalidInput); }
    let priority = read_sched_param(param_ptr)?;
    let target = scheduling_target(pid)?;
    let euid = current_pcb().lock().model.cred.euid;
    let mut thread = target.lock();
    let model = &mut thread.model;
    let old = model.scheduling;
    let reset = policy.map_or(old.reset_on_fork, |p| p & RESET_ON_FORK != 0);
    let policy = policy.map_or(old.policy, |p| p & !RESET_ON_FORK);
    // Deadline scheduling requires runtime/deadline/period via sched_setattr.
    if !sched_policy_valid(policy) || policy == SCHED_DEADLINE {
        return Err(AxError::InvalidInput);
    }
    let (min, max) = sched_priority_bounds(policy);
    if !(min..=max).contains(&priority) { return Err(AxError::InvalidInput); }
    if euid != 0 {
        let limit = model.rlimits.lock().get(crate::cred::RLIMIT_RTPRIO).unwrap().cur;
        let nice_limit = model.rlimits.lock().get(crate::cred::RLIMIT_NICE).unwrap().cur;
        let rt = matches!(policy, SCHED_FIFO | SCHED_RR);
        if (euid != model.cred.euid && euid != model.cred.uid)
            || (rt && policy != old.policy && limit == 0)
            || (rt && priority > usize::from(old.priority) && priority as u64 > limit)
            || (old.reset_on_fork && !reset)
            || (old.policy == SCHED_IDLE && policy != SCHED_IDLE && (20 - model.nice) as u64 > nice_limit)
        { return Err(linux_err(LinuxError::EPERM)); }
    }
    let settings = crate::cred::SchedSettings { policy, priority: priority as u8, reset_on_fork: reset };
    if let Some(task) = model.task_ref.upgrade() {
        axtask::set_task_policy(&task, settings.class());
    }
    model.scheduling = settings;
    Ok(0)
}

fn sys_setscheduler(pid: usize, policy: usize, param_ptr: usize) -> AxResult<isize> {
    update_schedule(pid, Some(policy as u32 as usize), param_ptr)
}

fn sys_setparam(pid: usize, param_ptr: usize) -> AxResult<isize> {
    update_schedule(pid, None, param_ptr)
}

fn sys_getscheduler(pid: usize) -> AxResult<isize> {
    let schedule = scheduling_target(pid)?.lock().model.scheduling;
    Ok((schedule.policy | if schedule.reset_on_fork { RESET_ON_FORK } else { 0 }) as isize)
}

fn sys_getparam(pid: usize, param_ptr: usize) -> AxResult<isize> {
    if param_ptr == 0 { return Err(AxError::InvalidInput); }
    let priority = scheduling_target(pid)?.lock().model.scheduling.priority;
    write_sched_param(param_ptr, usize::from(priority))?;
    Ok(0)
}

fn sys_get_priority_max(policy: usize) -> AxResult<isize> {
    if !sched_policy_valid(policy) {
        return Err(AxError::InvalidInput);
    }
    Ok(sched_priority_bounds(policy).1 as isize)
}

fn sys_get_priority_min(policy: usize) -> AxResult<isize> {
    if !sched_policy_valid(policy) {
        return Err(AxError::InvalidInput);
    }
    Ok(sched_priority_bounds(policy).0 as isize)
}

/// FIFO has no quantum. RR consumes a fixed quantum of running CPU time.
fn sys_sched_rr_get_interval(pid: usize, ts_ptr: usize) -> AxResult<isize> {
    let policy = scheduling_target(pid)?.lock().model.scheduling.policy;
    let ns: u64 = match policy {
        SCHED_FIFO => 0,
        SCHED_RR => axtask::RR_INTERVAL_NS,
        _ => axhal::time::NANOS_PER_SEC / axconfig::TICKS_PER_SEC as u64,
    };
    let mut buf = [0u8; 16];
    buf[8..].copy_from_slice(&ns.to_le_bytes());
    let pcb = current_pcb();
    let guard = pcb.lock();
    write_user_bytes(&guard, ts_ptr, &buf)?;
    Ok(0)
}

fn sys_setpriority(which: usize, who: usize, requested: isize) -> AxResult<isize> {
    let targets = priority_targets(which, who)?;
    let nice = (requested as i32).clamp(-20, 19);
    let euid = current_pcb().lock().model.cred.euid;
    let mut error = None;
    for target in targets {
        let mut task = target.lock();
        let model = &mut task.model;
        if euid != 0 && euid != model.cred.uid && euid != model.cred.euid {
            error = Some(linux_err(LinuxError::EPERM));
            continue;
        }
        if euid != 0 && nice < model.nice && (20 - nice) as u64 > model.rlimits.lock().get(crate::cred::RLIMIT_NICE).unwrap().cur {
            error = Some(linux_err(LinuxError::EACCES));
            continue;
        }
        if let Some(handle) = model.task_ref.upgrade() {
            axtask::set_task_nice(&handle, nice as isize);
        }
        model.nice = nice;
    }
    error.map_or(Ok(0), Err)
}

fn sys_getpriority(which: usize, who: usize) -> AxResult<isize> {
    let targets = priority_targets(which, who)?;
    let best = targets.iter().map(|p| p.lock().model.nice).min().unwrap();
    Ok((20 - best) as isize)
}

/// `getrandom(2)`。
///
/// 真正的实现在 [`crate::drivers::chardev::random_bytes`] —— `/dev/urandom`
/// 与 `getrandom(2)` 必须是同一份熵源，否则"从 `/dev/urandom` 读到的种子"
/// 和"内核给的随机数"会是两条互不相干的序列。
fn sys_getrandom(buf_ptr: usize, len: usize) -> AxResult<isize> {
    // Cap like `read`/`write`: the buffer is filled in kernel memory first.
    let len = crate::uaccess::clamp_rw_count(len);
    if len == 0 {
        return Ok(0);
    }
    crate::trace_log!("getrandom: enter buf={:#x} len={}", buf_ptr, len);
    let pcb = current_pcb();
    let guard = pcb.lock();
    crate::trace_log!("getrandom: pcb locked");
    let mut out = alloc::vec![0u8; len];
    crate::drivers::chardev::random_bytes(&mut out);
    crate::trace_log!("getrandom: writing back");
    write_user_bytes(&guard, buf_ptr, &out)?;
    crate::trace_log!("getrandom: done");
    Ok(len as isize)
}


// ============================================================
// Helper functions
// ============================================================

/// Read a null-terminated string from user space.
///
/// Delegates to [`crate::uaccess::read_c_string`], which walks the string page
/// by page instead of demanding that a whole 4 KiB block be mapped -- a short
/// path at the very end of a mapping used to fail with `EFAULT`.
fn read_user_string(
    pcb_guard: &axstd::sync::MutexGuard<'_, ProcessControlBlock>,
    ptr: usize,
    max_len: usize,
) -> AxResult<String> {
    crate::uaccess::read_c_string(&pcb_guard.aspace.lock(), ptr, max_len)
}

/// Write a u32 value to user space.
fn write_user_u32(
    pcb_guard: &axstd::sync::MutexGuard<'_, ProcessControlBlock>,
    ptr: usize,
    val: u32,
) -> AxResult<()> {
    crate::uaccess::copy_to_user_u32(&mut *pcb_guard.aspace.lock(), ptr, val)
}

/// Read an ELF file from the VFS (ext4 mounted as root).
fn read_elf_from_disk(path: &str) -> AxResult<Vec<u8>> {
    axstd::fs::read(path).map_err(|e| {
        axlog::warn!("Failed to read {} from VFS: {:?}", path, e);
        AxError::Io
    })
}

use axhal::paging::MappingFlags;

// ============================================================
// Signal syscalls
// ============================================================

/// sys_kill: Send a signal to a process.
///
/// 阶段 5：信号是"进程定向"的。`pid` 既可以是一个 TGID（进程号），也可以是组内
/// 某个线程的 TID（Linux 同样接受），这里统一解析成线程组，然后**组播**给组内
/// 每个线程（见 [`crate::task::send_signal_to_group`]）。只投给单个线程的是
/// [`sys_tgkill`] / [`sys_tkill`]。
///
/// # Arguments
/// * `pid` - Target process (TID of any thread of it); `0` = the caller's
///   process group, `-1` = every process except `init` and the caller,
///   `< -1` = the process group `-pid`
/// * `signum` - Signal number to send (0 = only check that the target exists)
fn sys_kill(pid: usize, signum: usize) -> AxResult<isize> {
    if signum > process::MAX_SIGNUM {
        return Err(AxError::InvalidInput);
    }

    let sender = {
        let task = current_pcb();
        let g = task.lock();
        crate::cred::SigInfo::user(signum as i32, g.tgid as i32, g.model.cred.uid)
    };
    let send = |tgid| {
        if signum == 0 { return true; }
        if signum == crate::task::SIGKILL || signum == crate::task::SIGCONT || crate::task::signal_stops(signum) {
            crate::task::send_signal_to_group(tgid, signum)
        } else {
            crate::task::send_group_info(tgid, sender).is_ok()
        }
    };
    let caller = current_tgid();
    let pid_i = pid as i32;

    // 阶段 8: the three "broadcast" forms of kill(2).
    if pid_i <= 0 {
        let pm = process::process_manager().lock();
        let targets: Vec<Pid> = if pid_i == -1 {
            // Everybody we are allowed to signal. Linux skips `init` (only a
            // privileged process may kill it) and, in practice, the caller.
            pm.pcb_snapshot().into_iter().filter_map(|entry| {
                let task = entry.lock();
                (task.pid == task.tgid && task.pid != process::INIT_PID && task.pid != caller)
                    .then_some(task.tgid)
            }).collect()
        } else {
            let pgid = if pid == 0 {
                // Our own process group.
                pm.group_of(caller).map(|(pgid, _)| pgid).ok_or(AxError::NoSuchProcess)?
            } else {
                pid_i.unsigned_abs() as Pid
            };
            pm.pids_in_pgroup(pgid)
        };
        drop(pm);

        return signal_permitted_groups(targets, signum, send);
    }

    // Resolve the target to a thread group. A TID of a worker thread is accepted
    // and mapped to its group, exactly like Linux' kill(2).
    let tgid = {
        let pcb = process::process_manager()
            .lock()
            .get(pid)
            .ok_or(AxError::NoSuchProcess)?;
        let tgid = pcb.lock().tgid;
        tgid
    };

    check_signal_permission(tgid, signum)?;
    if signum == 0 { return Ok(0); }

    // Self-signalling works through the same broadcast: any thread of the group
    // (including the caller) may pick it up.
    if send(tgid) {
        Ok(0)
    } else {
        Err(AxError::NoSuchProcess)
    }
}

/// sys_tgkill: Send a signal to one specific thread of a thread group.
///
/// Unlike [`sys_kill`] (which broadcasts over the whole group) this targets
/// exactly `tid`; `tgid` must be the thread group the thread belongs to, which
/// Linux checks the same way (it protects against a recycled TID).
fn sys_tgkill(tgid: usize, tid: usize, signum: usize) -> AxResult<isize> {
    if signum > process::MAX_SIGNUM || (tid as i32) <= 0 || (tgid as i32) <= 0 {
        return Err(AxError::InvalidInput);
    }

    let target = process::process_manager()
        .lock()
        .get(tid)
        .ok_or(AxError::NoSuchProcess)?;
    {
        let guard = target.lock();
        if guard.tgid != tgid {
            return Err(AxError::NoSuchProcess);
        }
    }

    if signum == 0 {
        return Ok(0);
    }
    // 维度一：线程定向投递同样要过凭证检查。
    check_signal_permission(tid, signum)?;
    let (sender, uid) = {
        let pcb = current_pcb();
        let g = pcb.lock();
        (g.tgid as i32, g.model.cred.uid)
    };
    let info = crate::cred::SigInfo::new(signum as i32, crate::cred::SigInfo::SI_TKILL, 0, sender, uid);
    crate::task::send_signal_info_to(tid, signum, Some(info))?;
    Ok(0)
}

/// sys_tkill: Send a signal to a single thread.
///
/// This is `tgkill` with the TID's own thread group; Linux deprecated `tkill`
/// in favour of `tgkill` because a TID may be recycled.
fn sys_tkill(tid: usize, signum: usize) -> AxResult<isize> {
    if (tid as i32) <= 0 || signum > process::MAX_SIGNUM { return Err(AxError::InvalidInput); }
    let tgid = {
        let pcb = process::process_manager()
            .lock()
            .get(tid)
            .ok_or(AxError::NoSuchProcess)?;
        let tgid = pcb.lock().tgid;
        tgid
    };
    sys_tgkill(tgid, tid, signum)
}

/// Examine and change a signal action using the Linux kernel ABI.
fn sys_sigaction(
    signum: usize,
    act_ptr: usize,
    oldact_ptr: usize,
    sigset_size: usize,
) -> AxResult<isize> {
    // RISC-V and LoongArch use a kernel-supplied trampoline. The signal
    // mask immediately follows the flags in their rt_sigaction ABI.
    const HAS_RESTORER: bool = !cfg!(any(target_arch = "riscv64", target_arch = "loongarch64")); // arch-identity-ok: Linux signal action layout
    const MASK_OFFSET: usize = if HAS_RESTORER { 24 } else { 16 };
    const ACTION_SIZE: usize = MASK_OFFSET + size_of::<u64>();

    if !HAS_RESTORER && sigset_size != size_of::<u64>() {
        return Err(AxError::InvalidInput);
    }
    if signum == 0 || signum > process::MAX_SIGNUM {
        return Err(AxError::InvalidInput);
    }

    // Cannot change action for SIGKILL or SIGSTOP
    if crate::task::signal_is_uncatchable(signum) {
        return Err(AxError::InvalidInput);
    }

    let pcb = current_pcb();
    let pcb_guard = pcb.lock();

    let new_action = if act_ptr != 0 {
        let buf = crate::uaccess::copy_from_user(&pcb_guard.aspace.lock(), act_ptr, ACTION_SIZE)?;
        let restorer = if HAS_RESTORER {
            u64::from_le_bytes(buf[16..24].try_into().unwrap()) as usize
        } else {
            0
        };
        Some(process::SigAction {
            handler: u64::from_le_bytes(buf[0..8].try_into().unwrap()) as usize,
            flags: u64::from_le_bytes(buf[8..16].try_into().unwrap()) as u32,
            mask: axtask::SigSet::from_bits(u64::from_le_bytes(
                buf[MASK_OFFSET..ACTION_SIZE].try_into().unwrap(),
            )),
            restorer,
        })
    } else {
        None
    };

    let mut actions = pcb_guard.signal_actions.lock();
    let action = &mut actions[signum - 1];
    if oldact_ptr != 0 {
        let mut buf = [0u8; ACTION_SIZE];
        buf[0..8].copy_from_slice(&(action.handler as u64).to_le_bytes());
        buf[8..16].copy_from_slice(&(action.flags as u64).to_le_bytes());
        if HAS_RESTORER {
            buf[16..24].copy_from_slice(&(action.restorer as u64).to_le_bytes());
        }
        buf[MASK_OFFSET..ACTION_SIZE].copy_from_slice(&action.mask.bits().to_le_bytes());
        crate::uaccess::copy_to_user(&mut pcb_guard.aspace.lock(), oldact_ptr, &buf)?;
    }
    if let Some(new_action) = new_action {
        *action = new_action;
        let ignored = new_action.handler == crate::task::SIG_IGN ||
            (new_action.handler == crate::task::SIG_DFL && !crate::task::signal_default_terminates(signum)
                && !crate::task::signal_stops(signum));
        if ignored {
            let tgid = pcb_guard.tgid;
            pcb_guard.thread_group.lock().shared_pending.clear(signum as i32);
            drop(actions);
            drop(pcb_guard);
            let members = process::process_manager().lock().threads_of(tgid);
            for (_, task) in members {
                let g = task.lock();
                g.pending_signals.lock().remove(signum as i32);
                g.model.rt_pending.lock().clear(signum as i32);
            }
        }
    }

    Ok(0)
}

/// sys_sigprocmask: Examine and change the signal mask.
///
/// # Arguments
/// * `how` - SIG_BLOCK=0, SIG_UNBLOCK=1, SIG_SETMASK=2
/// * `set_ptr` - Pointer to new signal set (0 = no change)
/// * `oldset_ptr` - Pointer to store old signal set (0 = don't store)
fn sys_sigprocmask(how: usize, set_ptr: usize, oldset_ptr: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let pcb_guard = pcb.lock();

    // Save old mask if requested (8 bytes = sizeof(sigset_t) on RISC-V Linux)
    if oldset_ptr != 0 {
        let mask = pcb_guard.signal_mask.lock();
        let mask_u64 = mask.bits();
        crate::uaccess::copy_to_user_u64(
            &mut pcb_guard.aspace.lock(),
            oldset_ptr,
            mask_u64,
        )?;
    }

    // Set new mask if requested
    if set_ptr != 0 {
        let mut buf = [0u8; 8];
        buf.copy_from_slice(&crate::uaccess::copy_from_user(
            &pcb_guard.aspace.lock(),
            set_ptr,
            8,
        )?);
        let new_set_bits = u64::from_le_bytes(buf);
        let new_set = axtask::SigSet::from_bits(new_set_bits);

        let mut mask = pcb_guard.signal_mask.lock();
        match how {
            0 => { // SIG_BLOCK: add signals to mask
                let combined = mask.bits() | new_set.bits();
                mask.set_bits(combined);
            }
            1 => { // SIG_UNBLOCK: remove signals from mask
                let cleared = mask.bits() & !new_set.bits();
                mask.set_bits(cleared);
            }
            2 => { // SIG_SETMASK: set mask to new_set
                mask.set_bits(new_set.bits());
            }
            _ => return Err(AxError::InvalidInput),
        }
        // Cannot block SIGKILL or SIGSTOP
        mask.remove(crate::task::SIGKILL as i32);
        mask.remove(crate::task::SIGSTOP as i32);
    }

    Ok(0)
}

/// sys_sigreturn: Return from a signal handler.
///
/// This restores the original trap context from the signal frame
/// that was saved on the user stack when the signal was delivered.
fn sys_sigreturn() -> AxResult<isize> {
    // Use do_sigreturn from task module to restore the original context
    crate::task::do_sigreturn_syscall();
    Ok(0)
}

/// sys_sigpending: Examine pending signals.
///
/// # Arguments
/// * `set_ptr` - Pointer to store the pending signal set
fn sys_sigpending(set_ptr: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let pcb_guard = pcb.lock();
    let pending_u64 = crate::task::pending_bits(&pcb_guard) & pcb_guard.signal_mask.lock().bits();
    crate::uaccess::copy_to_user_u64(&mut pcb_guard.aspace.lock(), set_ptr, pending_u64)?;
    Ok(0)
}

/// sys_sigaltstack: Set and/or get signal stack.
///
/// # Arguments
/// * `ss_ptr` - Pointer to new signal stack structure (0 = no change)
/// * `old_ss_ptr` - Pointer to store old signal stack (0 = don't store)
///
/// Linux stack_t structure:
///   struct stack_t {
///       void *ss_sp;       // offset 0, 8 bytes
///       int ss_flags;      // offset 8, 4 bytes + 4 padding
///       size_t ss_size;    // offset 16, 8 bytes
///   };
fn sys_sigaltstack(new_ptr: usize, old_ptr: usize) -> AxResult<isize> {
    use process::SigStackInfo;
    let pcb = current_pcb();
    let guard = pcb.lock();
    let old = *guard.sig_stack.lock();
    let sp = crate::task::current_trap_cx_cached().x[2];
    let on_stack = old.size != 0 && sp > old.base && sp - old.base <= old.size;
    if new_ptr != 0 {
        let raw = read_user_vec(&guard, new_ptr, 24)?;
        if on_stack { return Err(linux_err(LinuxError::EPERM)); }
        let flags = u32::from_le_bytes(raw[8..12].try_into().unwrap());
        let mode = flags & !SigStackInfo::AUTODISARM;
        if !matches!(mode, 0 | 1 | 2) { return Err(AxError::InvalidInput); }
        let new = if mode == 2 { SigStackInfo::default() } else {
            let base = usize::from_le_bytes(raw[..8].try_into().unwrap());
            let size = usize::from_le_bytes(raw[16..24].try_into().unwrap());
            if size < 2048 { return Err(AxError::NoMemory); }
            SigStackInfo { base, size, flags: flags & SigStackInfo::AUTODISARM }
        };
        *guard.sig_stack.lock() = new;
    }
    if old_ptr != 0 {
        let flags = if old.size == 0 { 2 } else {
            (old.flags & SigStackInfo::AUTODISARM) | u32::from(on_stack)
        };
        let mut raw = [0u8; 24];
        raw[..8].copy_from_slice(&old.base.to_le_bytes());
        raw[8..12].copy_from_slice(&flags.to_le_bytes());
        raw[16..24].copy_from_slice(&old.size.to_le_bytes());
        write_user_bytes(&guard, old_ptr, &raw)?;
    }
    Ok(0)
}

// ============================================================
// 维度一：凭证（credentials）
// ============================================================
//
// 这一组 syscall 的意义不是"多几个调用"，而是让 `cred` 成为进程的**输入
// 参数**：信号能不能发、`setuid` 位生不生效、`/proc/<pid>/status` 报什么，
// 全部读同一份数据。之前它们一律返回 0，等于"每个进程都是 root"，
// 安全边界为零。

/// 修改当前线程的凭证，`EPERM` 由 [`crate::cred::Cred`] 的语义决定。
fn proc_cred_update<F>(f: F) -> AxResult<isize>
where
    F: FnOnce(&mut crate::cred::Cred) -> Result<(), ()>,
{
    let pcb = current_pcb();
    let mut guard = pcb.lock();
    let mut cred = guard.model.cred.clone();
    if f(&mut cred).is_err() {
        return Err(linux_err(LinuxError::EPERM));
    }
    cred.fixup_uid_capabilities(&guard.model.cred);
    #[cfg(target_arch = "riscv64")]
    if (cred.euid, cred.egid, cred.fsuid, cred.fsgid) !=
        (guard.model.cred.euid, guard.model.cred.egid, guard.model.cred.fsuid, guard.model.cred.fsgid) {
        guard.model.dumpable.store(false, Ordering::Release);
    }
    guard.model.cred = cred;
    Ok(0)
}

fn sys_getresuid(ruid: usize, euid: usize, suid: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let guard = pcb.lock();
    let c = guard.model.cred.clone();
    if ruid != 0 {
        write_user_u32(&guard, ruid, c.uid)?;
    }
    if euid != 0 {
        write_user_u32(&guard, euid, c.euid)?;
    }
    if suid != 0 {
        write_user_u32(&guard, suid, c.suid)?;
    }
    Ok(0)
}

fn sys_setresuid(r: usize, e: usize, s: usize) -> AxResult<isize> {
    proc_cred_update(|c| c.set_resuid(r as u32, e as u32, s as u32))
}

fn sys_setuid(uid: usize) -> AxResult<isize> {
    proc_cred_update(|c| c.set_uid(uid as u32))
}

/// `seteuid(2)`：RISC-V 的 asm-generic 没有独立编号，glibc 用
/// `setresuid(-1, euid, -1)` 实现；保留这个函数是为了让"语义映射"完整可读。
#[allow(dead_code)]
fn sys_seteuid(uid: usize) -> AxResult<isize> {
    proc_cred_update(|c| c.set_euid(uid as u32))
}

fn sys_setreuid(r: usize, e: usize) -> AxResult<isize> {
    proc_cred_update(|c| c.set_reuid(r as u32, e as u32))
}

fn sys_getresgid(rgid: usize, egid: usize, sgid: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let guard = pcb.lock();
    let c = guard.model.cred.clone();
    if rgid != 0 {
        write_user_u32(&guard, rgid, c.gid)?;
    }
    if egid != 0 {
        write_user_u32(&guard, egid, c.egid)?;
    }
    if sgid != 0 {
        write_user_u32(&guard, sgid, c.sgid)?;
    }
    Ok(0)
}

fn sys_setresgid(r: usize, e: usize, s: usize) -> AxResult<isize> {
    proc_cred_update(|c| c.set_resgid(r as u32, e as u32, s as u32))
}

fn sys_setgid(gid: usize) -> AxResult<isize> {
    proc_cred_update(|c| c.set_gid(gid as u32))
}

/// `setegid(2)`：同 `seteuid`，glibc 用 `setresgid(-1, egid, -1)` 实现。
#[allow(dead_code)]
fn sys_setegid(gid: usize) -> AxResult<isize> {
    proc_cred_update(|c| c.set_egid(gid as u32))
}

fn sys_setregid(r: usize, e: usize) -> AxResult<isize> {
    proc_cred_update(|c| c.set_regid(r as u32, e as u32))
}

/// `setfsuid(2)`：只改文件访问用的 fsuid，返回**旧值**（Linux 的怪约定）。
fn sys_setfsuid(uid: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let mut guard = pcb.lock();
    let old = guard.model.cred.fsuid;
    if uid as u32 == u32::MAX { return Ok(old as isize); }
    if guard.model.cred.capabilities.has(crate::cred::CAP_SETUID)
        || [guard.model.cred.uid, guard.model.cred.euid, guard.model.cred.suid].contains(&(uid as u32))
    {
        if cfg!(target_arch = "riscv64") && old != uid as u32 { guard.model.dumpable.store(false, Ordering::Release); }
        guard.model.cred.set_fsuid(uid as u32);
    }
    Ok(old as isize)
}

fn sys_setfsgid(gid: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let mut guard = pcb.lock();
    let old = guard.model.cred.fsgid;
    if gid as u32 == u32::MAX { return Ok(old as isize); }
    if guard.model.cred.capabilities.has(crate::cred::CAP_SETGID)
        || [guard.model.cred.gid, guard.model.cred.egid, guard.model.cred.sgid].contains(&(gid as u32))
    {
        if cfg!(target_arch = "riscv64") && old != gid as u32 { guard.model.dumpable.store(false, Ordering::Release); }
        guard.model.cred.fsgid = gid as u32;
    }
    Ok(old as isize)
}

fn sys_getgroups(size: usize, list: usize) -> AxResult<isize> {
    let size = size as i32;
    if size < 0 {
        return Err(AxError::InvalidInput);
    }
    let pcb = current_pcb();
    let guard = pcb.lock();
    let groups = &guard.model.cred.groups;
    if size != 0 {
        if (size as usize) < groups.len() {
            return Err(AxError::InvalidInput);
        }
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(groups.len() * 4).map_err(|_| AxError::NoMemory)?;
        for gid in groups.iter() {
            bytes.extend_from_slice(&gid.to_ne_bytes());
        }
        if !bytes.is_empty() {
            write_user_bytes(&guard, list, &bytes)?;
        }
    }
    Ok(groups.len() as isize)
}

fn sys_setgroups(size: usize, list: usize) -> AxResult<isize> {
    const NGROUPS_MAX: usize = 65_536;
    let pcb = current_pcb();
    let mut guard = pcb.lock();
    if !guard.model.cred.capabilities.has(crate::cred::CAP_SETGID) {
        return Err(linux_err(LinuxError::EPERM));
    }
    let count = size as u32 as usize;
    if count > NGROUPS_MAX {
        return Err(AxError::InvalidInput);
    }
    let mut groups = Vec::new();
    if count != 0 {
        let bytes = read_user_vec(&guard, list, count * 4)?;
        groups.try_reserve_exact(count).map_err(|_| AxError::NoMemory)?;
        for raw in bytes.chunks_exact(4) {
            let gid = u32::from_ne_bytes(raw.try_into().unwrap());
            if gid == u32::MAX {
                return Err(AxError::InvalidInput);
            }
            groups.push(gid);
        }
        groups.sort_unstable();
    }
    guard.model.cred.groups = Arc::new(groups);
    Ok(0)
}

// ============================================================
// Capability ABI and namespace syscalls
// ============================================================

/// Number of ABI rows, or None after writing the preferred version back.
fn capability_version(
    pcb: &axstd::sync::MutexGuard<'_, ProcessControlBlock>,
    header: usize,
) -> AxResult<Option<usize>> {
    const VERSION_1: u32 = 0x1998_0330;
    const VERSION_2: u32 = 0x2007_1026;
    const VERSION_3: u32 = 0x2008_0522;
    let version = read_user_vec(pcb, header, size_of::<u32>())?;
    match u32::from_ne_bytes(version.as_slice().try_into().unwrap()) {
        VERSION_1 => Ok(Some(1)),
        VERSION_2 | VERSION_3 => Ok(Some(2)),
        _ => {
            write_user_bytes(pcb, header, &VERSION_3.to_ne_bytes())?;
            Ok(None)
        }
    }
}

fn capability_pid(
    pcb: &axstd::sync::MutexGuard<'_, ProcessControlBlock>,
    header: usize,
) -> AxResult<i32> {
    let ptr = header.checked_add(size_of::<u32>()).ok_or(AxError::BadAddress)?;
    let pid = read_user_vec(pcb, ptr, size_of::<i32>())?;
    Ok(i32::from_ne_bytes(pid.as_slice().try_into().unwrap()))
}

const CAPABILITY_ROW_SIZE: usize = 3 * size_of::<u32>();

fn sys_capget(header: usize, data: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let guard = pcb.lock();
    let rows = capability_version(&guard, header)?;
    if data == 0 {
        return Ok(0);
    }
    let rows = rows.ok_or(AxError::InvalidInput)?;
    let pid = capability_pid(&guard, header)?;
    if pid < 0 {
        return Err(AxError::InvalidInput);
    }
    let caps = if pid == 0 || pid as usize == guard.pid {
        let caps = guard.model.cred.capabilities;
        drop(guard);
        caps
    } else {
        drop(guard);
        let target = process::process_manager().lock().get(pid as usize)
            .ok_or(AxError::NoSuchProcess)?;
        let caps = target.lock().model.cred.capabilities;
        caps
    };
    let mut packed = [0u8; CAPABILITY_ROW_SIZE * 2];
    for (index, row) in packed.chunks_exact_mut(CAPABILITY_ROW_SIZE).take(rows).enumerate() {
        let shift = 32 * index;
        row[0..4].copy_from_slice(&((caps.effective >> shift) as u32).to_ne_bytes());
        row[4..8].copy_from_slice(&((caps.permitted >> shift) as u32).to_ne_bytes());
        row[8..12].copy_from_slice(&((caps.inheritable >> shift) as u32).to_ne_bytes());
    }
    write_user_bytes(&pcb.lock(), data, &packed[..rows * CAPABILITY_ROW_SIZE])?;
    Ok(0)
}

fn sys_capset(header: usize, data: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let mut guard = pcb.lock();
    let rows = capability_version(&guard, header)?.ok_or(AxError::InvalidInput)?;
    let pid = capability_pid(&guard, header)?;
    if pid != 0 && pid as usize != guard.pid {
        return Err(linux_err(LinuxError::EPERM));
    }
    let data = read_user_vec(&guard, data, rows * CAPABILITY_ROW_SIZE)?;
    let mut sets = [0u64; 3];
    for (index, row) in data.chunks_exact(CAPABILITY_ROW_SIZE).enumerate() {
        for (set, word) in sets.iter_mut().zip(row.chunks_exact(4)) {
            *set |= (u32::from_ne_bytes(word.try_into().unwrap()) as u64) << (index * 32);
        }
    }
    let [effective, permitted, inheritable] = sets;
    guard.model.cred.capabilities.set(effective, permitted, inheritable).map_err(linux_err)?;
    Ok(0)
}

fn sys_unshare(flags: usize) -> AxResult<isize> {
    if flags == 0 { return Ok(0); }
    let sem = CLONE_SYSVSEM as usize;
    let files = CLONE_FILES as usize;
    let fs = CLONE_FS as usize;
    if flags & !(CLONE_NEWUTS | CLONE_NEWIPC | CLONE_NEWNS | sem | files | fs) != 0 { return Err(AxError::InvalidInput); }
    let pcb = current_pcb();
    let mut guard = pcb.lock();
    if flags & (CLONE_NEWUTS | CLONE_NEWIPC | CLONE_NEWNS) != 0 && !guard.model.cred.is_root() {
        return Err(linux_err(LinuxError::EPERM));
    }
    // Mounts are still global. Reject this request before changing any resources.
    if flags & CLONE_NEWNS != 0 { return Err(AxError::InvalidInput); }
    if flags & files != 0 { guard.unshare_files(); }
    if flags & fs != 0 && Arc::strong_count(&guard.fs_context) > 1 {
        let private = guard.fs_context.lock().clone();
        guard.fs_context = Arc::new(Mutex::new(private));
    }
    if flags & CLONE_NEWUTS != 0 {
        let names = guard.model.uts.lock().clone();
        guard.model.uts = Arc::new(Mutex::new(names));
    }
    let old_undo = if flags & (CLONE_NEWIPC | sem) != 0 { guard.sem_undo.take() } else { None };
    if flags & CLONE_NEWIPC != 0 { guard.ipc = Arc::default(); }
    let tgid = guard.tgid;
    drop(guard);
    if let Some(undo) = old_undo { undo.exiting(tgid); }
    Ok(0)
}

fn sys_setns(_fd: usize, _nstype: usize) -> AxResult<isize> {
    Err(linux_err(LinuxError::ENOSYS))
}

use memory_addr::MemoryAddr;

// ============================================================
// 维度三：实时信号队列（sigqueue / sigtimedwait / sigsuspend）
// ============================================================
//
// 标准信号（1..=31）用位图，语义是"有没有"；实时信号（32..=64）必须**排队**，
// 否则 `sigqueue(p, SIGRTMIN, {.sival_int = i})` 连发 N 次只收到 1 次，
// `si_value` 也会丢。这里用 PCB 上的 `model.rt_pending` 实现队列语义。

/// 读一个 `siginfo_t`（128 字节，只取 `si_signo/si_code/si_value`）。
fn read_siginfo(
    guard: &axstd::sync::MutexGuard<'_, ProcessControlBlock>,
    ptr: usize,
) -> AxResult<crate::cred::SigInfo> {
    let raw = read_user_vec(guard, ptr, 128)?;
    let signo = i32::from_le_bytes(raw[0..4].try_into().unwrap());
    let code = i32::from_le_bytes(raw[8..12].try_into().unwrap());
    let value = u64::from_le_bytes(raw[24..32].try_into().unwrap()) as usize;
    let pid = i32::from_le_bytes(raw[16..20].try_into().unwrap());
    let uid = u32::from_le_bytes(raw[20..24].try_into().unwrap());
    Ok(crate::cred::SigInfo::new(signo, code, value, pid, uid))
}

/// 写一个 `siginfo_t`（`rt_sigtimedwait` 的返回载荷）。
fn write_siginfo(
    guard: &axstd::sync::MutexGuard<'_, ProcessControlBlock>,
    ptr: usize,
    info: &crate::cred::SigInfo,
) -> AxResult<()> {
    let mut raw = [0u8; 128];
    raw[0..4].copy_from_slice(&info.signo.to_le_bytes());
    raw[8..12].copy_from_slice(&info.code.to_le_bytes());
    raw[16..20].copy_from_slice(&info.pid.to_le_bytes());
    raw[20..24].copy_from_slice(&info.uid.to_le_bytes());
    raw[24..32].copy_from_slice(&(info.value as u64).to_le_bytes());
    write_user_bytes(guard, ptr, &raw)
}

/// Enqueue one process-directed signal with user-supplied information.
fn sys_rt_sigqueueinfo(pid: i32, signo: usize, uinfo: usize) -> AxResult<isize> {
    if pid <= 0 { return Err(AxError::NoSuchProcess); }
    if signo > 64 { return Err(AxError::InvalidInput); }
    let target = pid as usize;
    let info = user_queue_info(target, signo, uinfo)?;
    check_signal_permission(target, signo)?;
    let pcb = process::process_manager().lock().get(target).ok_or(AxError::NoSuchProcess)?;
    let group = pcb.lock().tgid;
    if signo != 0 { crate::task::send_group_info(group, info)?; }
    Ok(0)
}

fn user_queue_info(tid: usize, signo: usize, uinfo: usize) -> AxResult<crate::cred::SigInfo> {
    let pcb = current_pcb();
    let g = pcb.lock();
    let mut info = read_siginfo(&g, uinfo)?;
    if tid != g.pid && (info.code >= 0 || info.code == crate::cred::SigInfo::SI_TKILL) {
        return Err(linux_err(LinuxError::EPERM));
    }
    info.signo = signo as i32;
    Ok(info)
}

/// `rt_tgsigqueueinfo(2)`：把带载荷的信号投给**某一个线程**。
fn sys_rt_tgsigqueueinfo(tgid: usize, tid: usize, signo: usize, uinfo: usize) -> AxResult<isize> {
    if tgid == 0 || tid == 0 || signo > 64 { return Err(AxError::InvalidInput); }
    let info = user_queue_info(tid, signo, uinfo)?;
    let target = process::process_manager().lock().get(tid).ok_or(AxError::NoSuchProcess)?;
    if target.lock().tgid != tgid { return Err(AxError::NoSuchProcess); }
    check_signal_permission(tid, signo)?;
    if signo != 0 { crate::task::send_signal_info_to(tid, signo, Some(info))?; }
    Ok(0)
}


/// `rt_sigtimedwait(2)`：同步等待 `set` 里的信号，并把 `siginfo_t` 交给调用者。
///
/// 这是**取出**而不是"看一眼"：信号从实时队列/位图里被移走，返回它的
/// `si_value`。`timeout` 非空时按 10 ms 粒度轮询，超时返回 `EAGAIN`。
fn sys_rt_sigtimedwait(
    set_ptr: usize,
    info_ptr: usize,
    timeout_ptr: usize,
    sigsetsize: usize,
) -> AxResult<isize> {
    if sigsetsize != 8 {
        return Err(AxError::InvalidInput);
    }
    let pcb = current_pcb();
    let want = {
        let g = pcb.lock();
        let raw = read_user_vec(&g, set_ptr, 8)?;
        u64::from_le_bytes(raw[0..8].try_into().unwrap())
    };
    // The caller normally blocks the signals it is waiting for. Its
    // asynchronous delivery mask must not exclude them from a synchronous wait.
    let want = want & !(crate::task::signal_to_bit(crate::task::SIGKILL)
        | crate::task::signal_to_bit(crate::task::SIGSTOP));
    let timeout = if timeout_ptr == 0 { None } else { Some(read_timespec(timeout_ptr)?) };
    let started = axhal::time::monotonic_time();
    loop {
        let taken = crate::task::take_pending(&pcb.lock(), want);
        if let Some(info) = taken {
            if info_ptr != 0 {
                write_siginfo(&pcb.lock(), info_ptr, &info)?;
            }
            return Ok(info.signo as isize);
        }

        let tick = core::time::Duration::from_nanos(crate::timer::TICK_INTERVAL_NANOS);
        let delay = if let Some(timeout) = timeout {
            let elapsed = axhal::time::monotonic_time().saturating_sub(started);
            if elapsed >= timeout {
                return Err(linux_err(LinuxError::EAGAIN));
            }
            (timeout - elapsed).min(tick)
        } else {
            tick
        };
        if crate::task::pending_group_exit_code().is_some() || crate::task::has_interrupting_signal() {
            return Err(linux_err(LinuxError::EINTR));
        }
        axtask::sleep(delay);
    }
}

/// `sigsuspend(2)`：临时替换信号掩码并睡眠，直到有信号可递送。
///
/// 处理程序使用临时掩码进入，rt_sigreturn 从信号帧恢复原掩码。
fn sys_sigsuspend(mask_ptr: usize, sigsetsize: usize) -> AxResult<isize> {
    if sigsetsize != 8 {
        return Err(AxError::InvalidInput);
    }
    let pcb = current_pcb();
    let old = {
        let g = pcb.lock();
        let raw = read_user_vec(&g, mask_ptr, 8)?;
        let newbits = u64::from_le_bytes(raw[0..8].try_into().unwrap());
        let mut m = g.signal_mask.lock();
        let old = m.bits();
        // SIGKILL and SIGSTOP remain deliverable under the temporary mask.
        let unmaskable = signal_to_bit(crate::task::SIGKILL) | signal_to_bit(crate::task::SIGSTOP);
        m.set_bits(newbits & !unmaskable);
        old
    };

    loop {
        if crate::task::has_interrupting_signal() {
            // The temporary mask remains active while the trap path selects
            // the handler. rt_sigreturn restores the caller's original mask.
            pcb.lock().suspend_saved_mask = Some(old);
            break;
        }
        if crate::task::pending_group_exit_code().is_some() {
            pcb.lock().signal_mask.lock().set_bits(old);
            break;
        }
        axtask::sleep(core::time::Duration::from_millis(10));
    }
    Err(linux_err(LinuxError::EINTR))
}

/// 信号号 -> 位掩码（用于 `sigsuspend` 的"不可屏蔽"两位）。
fn signal_to_bit(signum: usize) -> u64 {
    if signum == 0 || signum > 64 {
        0
    } else {
        1u64 << (signum - 1)
    }
}


// ============================================================
// 维度五：ptrace —— 进程 P1 观察 / 控制进程 P2 的内部状态
// ============================================================
//
// 没有 ptrace，"调试器是什么"在模型里就无法解释：读写目标内存、读写寄存器、
// 单步、断点、截获 syscall 都属于这一层。这里实现的是**可用子集**：
//
// | 请求 | 支持 |
// |------|------|
// | `TRACEME` / `ATTACH` / `DETACH` / `CONT` / `SYSCALL` / `SINGLESTEP` | ✅ |
// | `PEEKTEXT` / `PEEKDATA` / `POKETEXT` / `POKEDATA` | ✅（经目标 aspace） |
// | `GETREGS` / `SETREGS` | ✅（`pc` + `x1..x31`） |
// | `GETSIGINFO` / `SETOPTIONS` / `GETEVENTMSG` / `KILL` | ✅ |
// | `GETREGSET` / `SETREGSET` | 映射到 `GETREGS`/`SETREGS` |

fn ptrace_target(pid: Pid, require_stop: bool) -> AxResult<Arc<axstd::sync::Mutex<ProcessControlBlock>>> {
    let target = process::process_manager().lock().get(pid).ok_or(AxError::NoSuchProcess)?;
    let tracer_tid = crate::task::current_tid();
    {
        let task = target.lock();
        if task.model.ptrace.tracer != Some(tracer_tid) || (require_stop
            && (task.state != ProcessState::Traced || task.model.ptrace.stop == crate::cred::TraceStop::None)) {
            return Err(AxError::NoSuchProcess);
        }
    }
    Ok(target)
}

/// 目标进程的 trap context（从它自己的 trap-context 用户页里读）。
fn target_trap_cx(
    target: &Arc<axstd::sync::Mutex<ProcessControlBlock>>,
) -> AxResult<TrapContext> {
    let g = target.lock();
    let mut cx = TrapContext::zeroed();
    let bytes = unsafe {
        core::slice::from_raw_parts_mut(
            &mut cx as *mut TrapContext as *mut u8,
            core::mem::size_of::<TrapContext>(),
        )
    };
    g.aspace
        .lock()
        .read(layout::trap_context_base(), bytes)?;
    Ok(cx)
}

fn sys_ptrace(request: usize, pid: usize, addr: usize, data: usize) -> AxResult<isize> {
    use crate::cred::{TraceStop, PTRACE_ATTACH, PTRACE_CONT, PTRACE_DETACH, PTRACE_KILL,
        PTRACE_PEEKDATA, PTRACE_PEEKTEXT, PTRACE_POKEDATA, PTRACE_POKETEXT,
        PTRACE_SINGLESTEP, PTRACE_SYSCALL, PTRACE_TRACEME};

    let caller = current_tgid();
    match request {
        PTRACE_TRACEME => {
            let pcb = current_pcb();
            let mut g = pcb.lock();
            if g.model.ptrace.is_traced() { return Err(linux_err(LinuxError::EPERM)); }
            let parent_tid = g.thread_group.lock().parent_tid;
            g.model.ptrace.tracer = Some(if parent_tid == 0 { g.ppid } else { parent_tid });
            g.model.ptrace.stop = TraceStop::None;
            Ok(0)
        }
        PTRACE_ATTACH => {
            let target = process::process_manager().lock().get(pid).ok_or(AxError::NoSuchProcess)?;
            let caller_uid = current_pcb().lock().model.cred.uid;
            {
                let mut g = target.lock();
                if g.tgid == caller || g.model.ptrace.is_traced() || g.state == ProcessState::Exited
                    || (caller_uid != 0 && (g.model.cred.uid != caller_uid
                        || g.model.cred.suid != caller_uid || g.model.cred.euid != caller_uid
                        || !g.model.dumpable.load(Ordering::Acquire))) {
                    return Err(linux_err(LinuxError::EPERM));
                }
                g.model.ptrace.attach(crate::task::current_tid());
                g.state = ProcessState::Traced;
                g.model.stop_reported = false;
            }
            let wq = target.lock().wait_queue.clone();
            wq.notify_all(true);
            crate::task::ptrace_stop(pid, crate::task::SIGSTOP);
            crate::trace_log!("ptrace: pid{} attached to pid{}", caller, pid);
            Ok(0)
        }
        PTRACE_CONT | PTRACE_SYSCALL | PTRACE_SINGLESTEP | PTRACE_DETACH => {
            let target = ptrace_target(pid, true)?;
            {
                let mut g = target.lock();
                if data > process::MAX_SIGNUM { return Err(linux_err(LinuxError::EIO)); }
                g.model.ptrace.resume_signal = data;
                if request == PTRACE_DETACH {
                    g.model.ptrace.detach();
                } else {
                    g.model.ptrace.cont();
                    if request == PTRACE_SYSCALL {
                        g.model.ptrace.in_syscall = false;
                    }
                }
                if matches!(g.state, ProcessState::Traced) {
                    g.state = ProcessState::Ready;
                }
                g.model.stop_reported = false;
            }
            let wq = target.lock().wait_queue.clone();
            wq.notify_all(true);
            Ok(0)
        }
        PTRACE_KILL => {
            ptrace_target(pid, false)?;
            crate::task::send_signal_info_to(pid, crate::task::SIGKILL, None)?;
            Ok(0)
        }
        PTRACE_PEEKTEXT | PTRACE_PEEKDATA => {
            let target = ptrace_target(pid, true)?;
            let mut buf = [0u8; 8];
            {
                let g = target.lock();
                buf.copy_from_slice(&crate::uaccess::copy_from_user(
                    &g.aspace.lock(),
                    addr,
                    8,
                )?);
            }
            Ok(u64::from_le_bytes(buf) as isize)
        }
        PTRACE_POKETEXT | PTRACE_POKEDATA => {
            let target = ptrace_target(pid, true)?;
            {
                let g = target.lock();
                crate::uaccess::copy_to_user_u64(
                    &mut g.aspace.lock(),
                    addr,
                    data as u64,
                )?;
            }
            Ok(0)
        }
        _ => ptrace_regs_and_info(request, pid, addr, data),
    }
}


/// ptrace 的寄存器 / siginfo / options 部分。
fn ptrace_regs_and_info(request: usize, pid: usize, addr: usize, data: usize) -> AxResult<isize> {
    use crate::cred::{TraceStop, PTRACE_GETEVENTMSG, PTRACE_GETREGS, PTRACE_GETREGSET,
        PTRACE_GETSIGINFO, PTRACE_SETOPTIONS, PTRACE_SETREGS, PTRACE_SETREGSET};

    match request {
        PTRACE_GETREGS | PTRACE_GETREGSET => {
            let target = ptrace_target(pid, true)?;
            let cx = target_trap_cx(&target)?;
            // RISC-V `user_regs_struct`：pc 在前，然后 x1..x31 顺序。
            let mut raw = [0u8; 32 * 8];
            raw[0..8].copy_from_slice(&(cx.sepc as u64).to_le_bytes());
            for i in 1..32 {
                raw[i * 8..i * 8 + 8].copy_from_slice(&(cx.x[i] as u64).to_le_bytes());
            }
            let pcb = current_pcb();
            let guard = pcb.lock();
            let dst = if request == PTRACE_GETREGSET { addr } else { data };
            write_user_bytes(&guard, dst, &raw)?;
            Ok(0)
        }
        PTRACE_SETREGS | PTRACE_SETREGSET => {
            let src = if request == PTRACE_SETREGSET { addr } else { data };
            let raw = {
                let pcb = current_pcb();
                let guard = pcb.lock();
                read_user_vec(&guard, src, 32 * 8)?
            };
            let target = ptrace_target(pid, true)?;
            let mut cx = target_trap_cx(&target)?;
            cx.sepc = u64::from_le_bytes(raw[0..8].try_into().unwrap()) as usize;
            for i in 1..32 {
                cx.x[i] = u64::from_le_bytes(raw[i * 8..i * 8 + 8].try_into().unwrap()) as usize;
            }
            {
                let g = target.lock();
                let bytes = unsafe {
                    core::slice::from_raw_parts(
                        &cx as *const TrapContext as *const u8,
                        core::mem::size_of::<TrapContext>(),
                    )
                };
                g.aspace
                    .lock()
                    .write(layout::trap_context_base(), bytes)?;
            }
            Ok(0)
        }
        PTRACE_GETSIGINFO => {
            let target = ptrace_target(pid, true)?;
            let info = {
                let g = target.lock();
                match (g.model.ptrace.delivery, g.model.ptrace.stop) {
                    (Some(info), _) => info,
                    (_, TraceStop::Signal(s)) => crate::cred::SigInfo::user(s as i32, 0, 0),
                    _ => return Err(linux_err(LinuxError::EINVAL)),
                }
            };
            let pcb = current_pcb();
            write_siginfo(&pcb.lock(), data, &info)?;
            Ok(0)
        }
        PTRACE_SETOPTIONS => {
            let target = ptrace_target(pid, true)?;
            let mut g = target.lock();
            g.model.ptrace.options = data as u32;
            Ok(0)
        }
        PTRACE_GETEVENTMSG => {
            ptrace_target(pid, true)?;
            let pcb = current_pcb();
            let guard = pcb.lock();
            write_user_bytes(&guard, data, &0u64.to_le_bytes())?;
            Ok(0)
        }
        _ => Err(AxError::Unsupported),
    }
}


/// A successful send to any permitted process satisfies a group request.
fn signal_permitted_groups(targets: Vec<Pid>, sig: usize, mut send: impl FnMut(Pid) -> bool) -> AxResult<isize> {
    let mut delivered = false;
    let mut error = AxError::NoSuchProcess;
    for tgid in targets {
        match check_signal_permission(tgid, sig) {
            Ok(()) => delivered |= send(tgid),
            Err(err) if err != AxError::NoSuchProcess => error = err,
            Err(_) => {}
        }
    }
    if delivered { Ok(0) } else { Err(error) }
}

/// Check sender real/effective UID against target real/saved UID. SIGCONT
/// also permits a sender in the target's session.
fn check_signal_permission(target: Pid, signum: usize) -> AxResult<()> {
    let receiver = process::process_manager().lock().get(target).ok_or(AxError::NoSuchProcess)?;
    let (target_group, uid, saved, session) = {
        let task = receiver.lock();
        (task.tgid, task.model.cred.uid, task.model.cred.suid, task.thread_group.clone())
    };
    let caller = current_pcb();
    let sender = caller.lock();
    let cred = &sender.model.cred;
    if sender.tgid == target_group || cred.is_root() || [uid, saved].contains(&cred.uid)
        || [uid, saved].contains(&cred.euid) {
        return Ok(());
    }
    let caller_session = sender.thread_group.clone();
    drop(sender);
    if signum == crate::task::SIGCONT {
        let caller_sid = caller_session.lock().sid;
        if caller_sid == session.lock().sid { return Ok(()); }
    }
    Err(linux_err(LinuxError::EPERM))
}

/// `getuid(2)` / `geteuid(2)` / `getgid(2)` / `getegid(2)` 的统一实现。
///
/// 维度一：以前这四个一律返回 0，等于告诉所有程序"你是 root"。现在读
/// `model.cred`，和 `setuid` 家族、`/proc/<pid>/status` 看到的是同一份数据。
fn sys_getuid_family(which: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let guard = pcb.lock();
    let c = guard.model.cred.clone();
    Ok(match which {
        SYS_GETUID => c.uid as isize,
        SYS_GETEUID => c.euid as isize,
        SYS_GETGID => c.gid as isize,
        _ => c.egid as isize,
    })
}


// ============================================================
// 维度四：事件对象 —— eventfd / timerfd / signalfd
// ============================================================
//
// 这三个 fd 的意义在于"把**非 fd 的事件**变成 fd"，从而能用同一套
// `poll`/`epoll` 等待：计数器（生产者/消费者通知）、定时器（超时）、
// 信号（把异步信号同步化成可读事件）。缺了它们，`poll` 只能等 I/O，
// 进程仍然没法"同时等信号和 I/O"。

fn now_ms() -> u64 {
    axhal::time::monotonic_time().as_millis() as u64
}

#[cfg(feature = "eventfd")]
fn sys_eventfd2(initval: u32, flags: u32) -> AxResult<isize> {
    const EFD_SEMAPHORE: u32 = 1;
    if flags & !(O_CLOEXEC | process::O_NONBLOCK | EFD_SEMAPHORE) != 0 {
        return Err(AxError::InvalidInput);
    }
    let obj = Arc::new(process::EventFdObj::new(initval, flags & EFD_SEMAPHORE != 0));
    let fd_flags = (flags & (O_CLOEXEC | process::O_NONBLOCK)) | O_RDWR;
    let pcb = current_pcb();
    let guard = pcb.lock();
    let mut table = guard.fd_table.lock();
    let fd = table
        .alloc_entry(
            guard.nofile_limit(), fd_flags,
            String::from("anon_inode:[eventfd]"),
            FdKind::EventFd(obj),
        )
        .ok_or_else(|| linux_err(LinuxError::EMFILE))?;
    Ok(fd as isize)
}

/// Create a timer bound to a clock implemented by this kernel.
fn sys_timerfd_create(clockid: usize, flags: usize) -> AxResult<isize> {
    let supported = (O_CLOEXEC | process::O_NONBLOCK) as usize;
    if flags & !supported != 0 || !matches!(clockid, CLOCK_REALTIME | CLOCK_MONOTONIC | CLOCK_BOOTTIME) {
        return Err(AxError::InvalidInput);
    }
    let obj = Arc::new(process::TimerFdObj { clockid, state: Mutex::new(Default::default()) });
    let pcb = current_pcb();
    let guard = pcb.lock();
    let fd = guard.fd_table.lock().alloc_entry(guard.nofile_limit(), flags as u32 | O_RDWR,
        String::from("anon_inode:[timerfd]"), FdKind::TimerFd(obj)).ok_or(AxError::TooManyOpenFiles)?;
    Ok(fd as isize)
}

fn timerfd_object(fd: usize) -> AxResult<Arc<process::TimerFdObj>> {
    match fd_entry_of(fd)?.kind {
        FdKind::TimerFd(timer) => Ok(timer),
        _ => Err(AxError::InvalidInput),
    }
}

fn timer_timespec_ns(bytes: &[u8]) -> AxResult<u64> {
    let seconds = i64::from_le_bytes(bytes[..8].try_into().unwrap());
    let ns = i64::from_le_bytes(bytes[8..16].try_into().unwrap());
    if seconds < 0 || !(0..1_000_000_000).contains(&ns) { return Err(AxError::InvalidInput); }
    Ok((seconds as u64).saturating_mul(1_000_000_000).saturating_add(ns as u64).min(i64::MAX as u64))
}

fn timer_spec(state: &mut process::TimerFdState) -> [u8; 32] {
    let remaining = state.refresh();
    let mut raw = [0; 32];
    for (pair, value) in raw.chunks_exact_mut(16).zip([state.interval, remaining]) {
        pair[..8].copy_from_slice(&(value / 1_000_000_000).to_le_bytes());
        pair[8..].copy_from_slice(&(value % 1_000_000_000).to_le_bytes());
    }
    raw
}

fn sys_timerfd_settime(fd: usize, flags: usize, new_ptr: usize, old_ptr: usize) -> AxResult<isize> {
    const ABSTIME: usize = 1;
    const CANCEL_ON_SET: usize = 2;
    if flags & !(ABSTIME | CANCEL_ON_SET) != 0 { return Err(AxError::InvalidInput); }
    let pcb = current_pcb();
    let raw = read_user_vec(&pcb.lock(), new_ptr, 32)?;
    let interval = timer_timespec_ns(&raw[..16])?;
    let value = timer_timespec_ns(&raw[16..])?;
    let timer = timerfd_object(fd)?;
    let old = {
        let mut state = timer.state.lock();
        let old = timer_spec(&mut state);
        state.interval = interval;
        state.expirations = 0;
        state.absolute_realtime = flags & ABSTIME != 0 && timer.clockid == CLOCK_REALTIME;
        state.deadline = if value == 0 || flags & ABSTIME != 0 { value }
            else { state.now().saturating_add(value) };
        old
    };
    if old_ptr != 0 { write_user_bytes(&pcb.lock(), old_ptr, &old)?; }
    Ok(0)
}

fn sys_timerfd_gettime(fd: usize, cur_ptr: usize) -> AxResult<isize> {
    let timer = timerfd_object(fd)?;
    let raw = timer_spec(&mut timer.state.lock());
    let pcb = current_pcb();
    write_user_bytes(&pcb.lock(), cur_ptr, &raw)?;
    Ok(0)
}

/// `signalfd4(2)`：`fd == -1` 时新建，否则更新已有对象的掩码。
fn sys_signalfd4(fd: isize, mask_ptr: usize, sizemask: usize, flags: usize) -> AxResult<isize> {
    if sizemask != 8 {
        return Err(AxError::InvalidInput);
    }
    const SFD_CLOEXEC: usize = 0o2000000;
    if flags & !(SFD_CLOEXEC | process::O_NONBLOCK as usize) != 0 { return Err(AxError::InvalidInput); }
    let mask = {
        let pcb = current_pcb();
        let guard = pcb.lock();
        let raw = read_user_vec(&guard, mask_ptr, 8)?;
        u64::from_le_bytes(raw[0..8].try_into().unwrap()) & !(signal_to_bit(crate::task::SIGKILL) | signal_to_bit(crate::task::SIGSTOP))
    };
    let pcb = current_pcb();
    let guard = pcb.lock();
    let mut table = guard.fd_table.lock();
    if fd >= 0 {
        if let Some(entry) = table.get_mut(fd as usize) {
            if let FdKind::SignalFd(o) = &entry.kind {
                o.mask.store(mask, Ordering::Release);
                return Ok(fd as isize);
            }
        }
        return Err(AxError::BadFileDescriptor);
    }
    let obj = Arc::new(process::SignalFdObj {
        mask: AtomicU64::new(mask),
    });
    let fd_flags = flags as u32 & (O_CLOEXEC | process::O_NONBLOCK);
    let new_fd = table
        .alloc_entry(
            guard.nofile_limit(), fd_flags,
            String::from("anon_inode:[signalfd]"),
            FdKind::SignalFd(obj),
        )
        .ok_or_else(|| linux_err(LinuxError::EMFILE))?;
    Ok(new_fd as isize)
}


// ============================================================
// 维度四：poll / select 的公共核心
// ============================================================
//
// 这是"进程能同时等一堆事件"的落点：`poll` 是原语，`select` 是它的
// fd_set 包装，`epoll` 是它的兴趣列表包装。所有等待点（pipe、socket、
// eventfd、timerfd、signalfd）都通过 [`fd_readiness`] 统一判定。

const POLLIN: i16 = 0x001;
const POLLPRI: i16 = 0x002;
const POLLOUT: i16 = 0x004;
const POLLERR: i16 = 0x008;
const POLLHUP: i16 = 0x010;
const POLLNVAL: i16 = 0x020;

/// 一个 `pollfd`。
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

pub(crate) fn eventfd_sample(event: &process::EventFdObj, requested: u32) -> (u32, [u64; 3]) {
    let (count, epochs) = event.sample();
    let mut ready = 0;
    if count > 0 { ready |= POLLIN as u32; }
    if count < process::EventFdObj::MAX { ready |= POLLOUT as u32; }
    (ready & requested, epochs)
}

/// 单个 fd 的就绪位（`SignalFd` 需要 PCB，单独在 [`poll_once`] 里补充）。
fn fd_readiness(kind: &FdKind, events: i16) -> i16 {
    let mut rev = 0i16;
    match kind {
        FdKind::SpecialPath => {}
        FdKind::PipeReadWrite(p) => {
            let queue = p.buffer.lock();
            if !queue.is_empty() { rev |= POLLIN; }
            if queue.occupied_capacity() < p.capacity() { rev |= POLLOUT; }
        }
        FdKind::PipeRead(p) => {
            if !p.buffer.lock().is_empty() {
                rev |= POLLIN;
            }
            if p.writers.load(Ordering::Acquire) == 0 {
                rev |= POLLHUP;
            }
        }
        FdKind::PipeWrite(p) => {
            if p.readers.load(Ordering::Acquire) == 0 {
                rev |= POLLERR;
            }
            if p.buffer.lock().occupied_capacity() < p.capacity() {
                rev |= POLLOUT;
            }
        }
        FdKind::SocketPair { rx, tx } if rx.datagrams.is_some() => {
            let receive = rx.datagrams.as_ref().unwrap();
            if receive.next_len().is_some() { rev |= POLLIN; }
            if receive.local_shutdown(true) {
                rev |= POLLIN | SocketPoll::READ_HANG_UP as i16;
                if tx.datagrams.as_ref().unwrap().local_shutdown(false) { rev |= POLLHUP; }
            }
            if tx.readers.load(Ordering::Acquire) == 0 || tx.datagrams.as_ref().unwrap().writable(tx.capacity()) {
                rev |= POLLOUT;
            }
        }
        FdKind::SocketPair { rx, tx } => {
            if !rx.buffer.lock().is_empty() || rx.writers.load(Ordering::Acquire) == 0 {
                rev |= POLLIN;
            }
            if rx.writers.load(Ordering::Acquire) == 0 {
                rev |= POLLHUP | SocketPoll::READ_HANG_UP as i16;
            }
            if tx.readers.load(Ordering::Acquire) != 0 && tx.buffer.lock().len() < tx.capacity() {
                rev |= POLLOUT;
            }
        }
        FdKind::EventFd(o) => return eventfd_sample(o, events as u32).0 as i16,
        FdKind::TimerFd(o) => {
            let mut state = o.state.lock();
            state.refresh();
            if state.expirations != 0 { rev |= POLLIN; }
        }
        FdKind::SignalFd(_) | FdKind::Epoll(_) => {}
        FdKind::Stdin => {
            #[cfg(has_external_irq)]
            if crate::irq::stdin_ready() {
                rev |= POLLIN;
            }
            #[cfg(not(has_external_irq))]
            {
                // Polling-only platforms cannot peek the generic console.
                rev |= POLLIN;
            }
        }
        FdKind::Dir => rev |= POLLIN,
        FdKind::Stdout | FdKind::StdErr | FdKind::File => rev |= POLLIN | POLLOUT,
        // 阶段 8：字符设备就绪状态由驱动报。串口在没有输入时仍然报"可读"，
        // 这与本内核 `read` 立即返回 0 的语义一致（阻塞读等的是数据，
        // 不是 `poll`）。
        FdKind::Char(node) => {
            let (readable, writable) = node.driver.ready();
            if readable {
                rev |= POLLIN;
            }
            if writable {
                rev |= POLLOUT;
            }
        }
        // 块设备永远可读；写会返回 EACCES，但仍然报 POLLOUT（Linux 也这样，
        // 错误在 `write` 里报，不在 `poll` 里报）。
        FdKind::Block(_) => rev |= POLLIN | POLLOUT,
    }
    if rev & POLLIN != 0 { rev |= SocketPoll::READ as i16; }
    if rev & POLLOUT != 0 { rev |= SocketPoll::WRITE as i16; }
    rev & (events | POLLERR | POLLHUP)
}

fn readiness_for_pcb(pcb: &ProcessControlBlock, kind: &FdKind, events: i16) -> i16 {
    let mut ready = fd_readiness(kind, events);
    if let FdKind::SignalFd(object) = kind {
        let mask = object.mask.load(Ordering::Acquire);
        let pending = crate::task::pending_bits(pcb);
        if events & POLLIN != 0 && pending & mask != 0 {
            ready |= POLLIN;
        }
    }
    ready
}

fn poll_once(pcb: &Arc<Mutex<ProcessControlBlock>>, fds: &mut [PollFd]) -> usize {
    let mut network_available = None;
    let mut ready = 0;
    for p in fds {
        p.revents = poll_fd(pcb, p.fd, p.events, &mut network_available);
        if p.revents != 0 {
            ready += 1;
        }
    }
    ready
}

/// The sixth pselect6 argument points to a kernel signal-set pointer and its size.
fn sys_select(nfds: usize, rfds: usize, wfds: usize, efds: usize, timeout_ptr: usize, mask_arg: usize)
    -> AxResult<isize>
{
    let nfds = nfds as i32;
    if nfds < 0 { return Err(AxError::InvalidInput); }
    let nfds = (nfds as usize).min(process::MAX_FD);
    let bytes = nfds.div_ceil(usize::BITS as usize) * size_of::<usize>();
    let pcb = current_pcb();
    let (mask, size) = if mask_arg == 0 { (0, 0) } else {
        let raw = read_user_vec(&pcb.lock(), mask_arg, 2 * size_of::<usize>())?;
        (usize::from_le_bytes(raw[..8].try_into().unwrap()), usize::from_le_bytes(raw[8..].try_into().unwrap()))
    };
    let deadline = if timeout_ptr == 0 { None } else {
        Some(axhal::time::monotonic_time().saturating_add(read_timespec(timeout_ptr)?))
    };
    let pointers = [rfds, wfds, efds];
    let guard = pcb.lock();
    let mut sets = alloc::vec::Vec::with_capacity(3);
    for ptr in pointers {
        sets.push(if ptr == 0 { alloc::vec![0; bytes] } else { read_user_vec(&guard, ptr, bytes)? });
    }
    drop(guard);
    let mut fds = Vec::new();
    for fd in 0..nfds {
        let mut events = 0;
        for (set, flag) in sets.iter().zip([POLLIN, POLLOUT, POLLPRI]) {
            if set[fd / 8] & (1 << (fd % 8)) != 0 { events |= flag; }
        }
        if events != 0 { fds.push(PollFd { fd: fd as i32, events, revents: 0 }); }
    }
    for set in &mut sets { set.fill(0); }
    let count = with_poll_sigmask(mask, size, || {
        // Without watched descriptors only a signal or the timeout can wake us.
        if fds.is_empty() {
            if let Some(end) = deadline {
                return interruptible_sleep(end, 0);
            }
        }
        loop {
            poll_once(&pcb, &mut fds);
            let mut ready_bits = 0;
            for fd in &fds {
                if fd.revents & POLLNVAL != 0 { return Err(AxError::BadFileDescriptor); }
                for (index, (request, result)) in [
                    (POLLIN, POLLIN | POLLHUP | POLLERR),
                    (POLLOUT, POLLOUT | POLLERR), (POLLPRI, POLLPRI),
                ].into_iter().enumerate() {
                    if fd.events & request != 0 && fd.revents & result != 0 {
                        sets[index][fd.fd as usize / 8] |= 1 << (fd.fd as usize % 8);
                        ready_bits += 1;
                    }
                }
            }
            let now = axhal::time::monotonic_time();
            if ready_bits > 0 || deadline.is_some_and(|d| d <= now) { return Ok(ready_bits); }
            if crate::task::pending_group_exit_code().is_some() || crate::task::has_interrupting_signal() {
                return Err(linux_err(LinuxError::EINTR));
            }
            let check = now.saturating_add(core::time::Duration::from_millis(5));
            let wake = deadline.map_or(check, |d| d.min(check));
            axtask::sleep_until(wake.saturating_add(core::time::Duration::from_nanos(axhal::time::epochoffset_nanos())));
        }
    })?;
    let guard = pcb.lock();
    for (ptr, set) in pointers.into_iter().zip(sets) {
        if ptr != 0 { write_user_bytes(&guard, ptr, &set)?; }
    }
    Ok(count)
}

/// 维度三：把 `brk` / `mmap_top` 写穿到线程组里的每个线程。
///
/// 用"只增不减"：`brk` 收缩时不应该把别的线程已经用到的更高地址抹掉，
/// 否则那个线程的堆会突然"消失"。
fn sync_group_mem(tgid: Pid, brk: VirtAddr, mmap_top: VirtAddr) {
    let threads = process::process_manager().lock().threads_of(tgid);
    for (_, pcb) in threads {
        let mut g = pcb.lock();
        if g.brk < brk {
            g.brk = brk;
        }
        if g.mmap_top < mmap_top {
            g.mmap_top = mmap_top;
        }
    }
}

