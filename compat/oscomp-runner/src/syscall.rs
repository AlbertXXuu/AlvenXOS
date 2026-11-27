
//! System call dispatch and implementation.
//!
//! This module provides the syscall dispatcher and implementations for
//! fork, execve, wait/waitpid, exit, clone, brk, mmap, and basic I/O.

extern crate alloc;

use alloc::{boxed::Box, collections::BTreeMap, string::String, sync::Arc, vec::Vec};
use axerrno::{AxError, AxResult, LinuxError};
use axmm::AddrSpace;
use memory_addr::VirtAddr;
use lazyinit::LazyInit;
use axstd::sync::Mutex;
use core::sync::atomic::{AtomicU64, AtomicUsize};

use crate::epoll::Epoll;
use crate::memfs;
use crate::net::SocketPoll;
use crate::process::{
    self, FdKind, FdTable, Pid, ProcessControlBlock, ProcessState,
    layout, O_RDONLY, O_WRONLY, O_RDWR, O_CREAT, O_TRUNC, O_CLOEXEC, O_DIRECTORY,
    O_EXCL, O_APPEND, AT_FDCWD,
};
use core::sync::atomic::Ordering;
use crate::trap::TrapContext;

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
pub const SYS_OPENAT:     usize = 56;
pub const SYS_CLOSE:      usize = 57;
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
pub const SYS_WAITPID:    usize = 260;
pub const SYS_SETPGID:    usize = 154;
pub const SYS_GETPGID:    usize = 155;
pub const SYS_GETSID:     usize = 156;
pub const SYS_SETSID:     usize = 157;
pub const SYS_SETPRIORITY: usize = 140;
pub const SYS_UMASK:      usize = 166;

// Memory
pub const SYS_BRK:        usize = 214;
pub const SYS_MMAP:       usize = 222;
pub const SYS_MUNMAP:     usize = 215;
pub const SYS_MPROTECT:   usize = 226;

// File system
pub const SYS_CHDIR:      usize = 49;
pub const SYS_GETCWD:     usize = 17;
pub const SYS_UNLINKAT:   usize = 35;
pub const SYS_MKDIRAT:    usize = 34;
pub const SYS_LINKAT:     usize = 37;
pub const SYS_RENAMEAT:   usize = 38;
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

// Time
pub const SYS_GETTIMEOFDAY: usize = 169;
pub const SYS_TIMES:       usize = 153;
pub const SYS_CLOCK_GETTIME: usize = 113;
pub const SYS_CLOCK_GETRES: usize = 114;
pub const SYS_CLOCK_NANOSLEEP: usize = 115;
pub const SYS_NANOSLEEP:   usize = 101;
pub const SYS_GETRUSAGE:   usize = 165;
pub const SYS_SYSINFO:     usize = 179;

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
pub const SYS_SEND:        usize = 211;
pub const SYS_RECV:        usize = 212;
pub const SYS_SHUTDOWN:    usize = 210;
pub const SYS_GETSOCKNAME: usize = 204;
pub const SYS_GETPEERNAME: usize = 205;
pub const SYS_SETSOCKOPT:  usize = 208;
pub const SYS_GETSOCKOPT:  usize = 209;
pub const SYS_SOCKETPAIR:  usize = 199;

// Other
pub const SYS_GETTID:     usize = 178;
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
pub const SYS_TRUNCATE:   usize = 45;
pub const SYS_FTRUNCATE:  usize = 46;
pub const SYS_FSYNC:      usize = 82;
pub const SYS_FDATASYNC:  usize = 83;
pub const SYS_FLOCK:      usize = 32;
pub const SYS_YIELD:      usize = 124;
pub const SYS_SCHED_YIELD: usize = 124;
pub const SYS_SET_TID_ADDRESS: usize = 96;
pub const SYS_PRCTL:      usize = 167;
pub const SYS_PRLIMIT64:  usize = 261;
pub const SYS_RSEQ:       usize = 293;
pub const SYS_MEMBARRIER: usize = 283;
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
pub const SYS_MADVISE:    usize = 233;
pub const SYS_MSYNC:      usize = 227;
pub const SYS_MLOCK:      usize = 228;
pub const SYS_MUNLOCK:    usize = 229;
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
pub const CLONE_VFORK:    u64 = 0x40000000;

// ============================================================
// Syscall dispatcher
// ============================================================

/// Dispatch a system call.
///
/// # Arguments
/// * `sys_num` - The system call number
/// * `args` - Up to 6 arguments (from registers a0-a5)
///
/// # Returns
/// The return value to be placed in a0 (positive on success,
/// negated error code on failure).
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
        SYS_CLONE      => sys_clone(args[0], args[1], args[2], args[3], args[4]),
        SYS_EXECVE     => sys_execve(args[0], args[1], args[2]),
        SYS_WAITPID    => sys_waitpid(args[0] as i32, args[1], args[2] as i32),
        SYS_EXIT       => sys_exit(args[0] as i32),
        SYS_EXIT_GROUP => sys_exit_group(args[0] as i32),
        SYS_GETPID     => sys_getpid(),
        SYS_GETPPID    => sys_getppid(),
        SYS_GETUID | SYS_GETEUID | SYS_GETGID | SYS_GETEGID => Ok(0),
        SYS_SETPRIORITY | SYS_UMASK => Ok(0),
        // 阶段 8: process groups / sessions.
        SYS_SETPGID    => sys_setpgid(args[0], args[1]),
        SYS_GETPGID    => sys_getpgid(args[0]),
        SYS_GETSID     => sys_getsid(args[0]),
        SYS_SETSID     => sys_setsid(),

        // Memory
        SYS_BRK        => sys_brk(args[0]),
        SYS_MMAP       => sys_mmap(args[0], args[1], args[2], args[3], args[4], args[5]),
        SYS_MUNMAP     => sys_munmap(args[0], args[1]),
        SYS_MPROTECT   => sys_mprotect(args[0], args[1], args[2]),

        // I/O
        SYS_READ       => sys_read(args[0], args[1], args[2]),
        SYS_WRITE      => sys_write(args[0], args[1], args[2]),
        SYS_READV      => sys_readv(args[0], args[1], args[2]),
        SYS_WRITEV     => sys_writev(args[0], args[1], args[2]),
        SYS_PREAD64    => sys_pread64(args[0], args[1], args[2], args[3] as i64),
        SYS_PWRITE64   => sys_pwrite64(args[0], args[1], args[2], args[3] as i64),
        SYS_OPENAT     => sys_openat(args[0], args[1], args[2], args[3]),
        SYS_CLOSE      => sys_close(args[0]),
        SYS_DUP        => sys_dup(args[0]),
        SYS_DUP3       => sys_dup3(args[0], args[1], args[2]),
        SYS_FCNTL      => sys_fcntl(args[0], args[1], args[2]),
        SYS_LSEEK      => sys_lseek(args[0], args[1] as i64, args[2]),
        SYS_IOCTL      => sys_ioctl(args[0], args[1], args[2]),
        SYS_PPOLL      => sys_ppoll(args[0], args[1], args[2], args[3], args[4]),
        SYS_EPOLL_CREATE1 => sys_epoll_create1(args[0] as u32),
        SYS_EPOLL_CTL => sys_epoll_ctl(args[0] as i32, args[1] as i32, args[2] as i32, args[3]),
        SYS_EPOLL_PWAIT => sys_epoll_pwait(
            args[0] as i32, args[1], args[2] as i32, args[3] as i32, args[4], args[5],
        ),
        SYS_FSTAT      => sys_fstat(args[0], args[1]),
        SYS_NEWFSTATAT => sys_newfstatat(args[0], args[1], args[2], args[3]),
        SYS_STATX      => sys_statx(args[0], args[1], args[2], args[3], args[4]),
        SYS_FACCESSAT | SYS_FACCESSAT2 => sys_faccessat(args[0], args[1], args[2]),
        SYS_GETDENTS64 => sys_getdents64(args[0], args[1], args[2]),

        // File system
        SYS_CHDIR      => sys_chdir(args[0]),
        SYS_GETCWD     => sys_getcwd(args[0], args[1]),
        SYS_MKDIRAT    => sys_mkdirat(args[0], args[1], args[2]),
        SYS_UNLINKAT   => sys_unlinkat(args[0], args[1], args[2]),
        SYS_LINKAT     => sys_linkat(args[0], args[1], args[2], args[3], args[4]),
        SYS_RENAMEAT   => sys_renameat(args[0], args[1], args[2], args[3]),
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
        SYS_FTRUNCATE  => sys_ftruncate(args[0], args[1]),
        SYS_FSYNC      => sys_fsync(args[0]),
        SYS_FDATASYNC  => sys_fdatasync(args[0]),
        SYS_FLOCK      => sys_flock(args[0], args[1]),

        // Time
        SYS_GETTIMEOFDAY => sys_gettimeofday(args[0]),
        SYS_TIMES      => sys_times(args[0]),
        SYS_CLOCK_GETTIME => sys_clock_gettime(args[0], args[1]),
        SYS_CLOCK_GETRES  => sys_clock_getres(args[0], args[1]),
        SYS_NANOSLEEP     => sys_nanosleep(args[0], args[1]),
        SYS_CLOCK_NANOSLEEP => sys_clock_nanosleep(args[0], args[1], args[2], args[3]),
        SYS_GETRUSAGE  => sys_getrusage(args[0], args[1]),
        SYS_SYSINFO    => sys_sysinfo(args[0]),
        SYS_UTIMENSAT  => Ok(0),

        // Signal
        SYS_KILL          => sys_kill(args[0], args[1]),
        SYS_TKILL         => sys_tkill(args[0], args[1]),
        SYS_TGKILL        => sys_tgkill(args[0], args[1], args[2]),
        SYS_SIGACTION | SYS_RT_SIGACTION => sys_sigaction(args[0], args[1], args[2]),
        SYS_SIGPROCMASK | SYS_RT_SIGPROCMASK => sys_sigprocmask(args[0], args[1], args[2]),
        SYS_SIGRETURN | SYS_RT_SIGRETURN => sys_sigreturn(),
        SYS_RT_SIGPENDING  => sys_sigpending(args[0]),
        SYS_SIGALTSTACK    => sys_sigaltstack(args[0], args[1]),

        // Network
        SYS_SOCKET     => crate::net::sys_socket(args[0], args[1], args[2]),
        SYS_BIND        => crate::net::sys_bind(args[0], args[1], args[2]),
        SYS_LISTEN      => crate::net::sys_listen(args[0], args[1]),
        SYS_ACCEPT      => crate::net::sys_accept(args[0], args[1], args[2]),
        SYS_ACCEPT4     => crate::net::sys_accept4(args[0], args[1], args[2], args[3]),
        SYS_CONNECT     => crate::net::sys_connect(args[0], args[1], args[2]),
        SYS_SENDTO      => crate::net::sys_sendto(args[0], args[1], args[2], args[3], args[4], args[5]),
        SYS_RECVFROM    => crate::net::sys_recvfrom(args[0], args[1], args[2], args[3], args[4], args[5]),
        SYS_SEND        => crate::net::sys_send(args[0], args[1], args[2], args[3]),
        SYS_RECV        => crate::net::sys_recv(args[0], args[1], args[2], args[3]),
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
        SYS_SET_TID_ADDRESS => sys_set_tid_address(args[0]),
        SYS_PRCTL      => sys_prctl(args[0], args[1], args[2], args[3]),
        SYS_PRLIMIT64  => sys_prlimit64(args[0], args[1], args[2], args[3]),
        SYS_RSEQ       => Ok(0),
        SYS_MEMBARRIER | SYS_SET_ROBUST_LIST | SYS_MLOCK | SYS_MUNLOCK => Ok(0),
        SYS_GET_ROBUST_LIST => sys_get_robust_list(args[0], args[1], args[2]),
        SYS_FUTEX      => sys_futex(args[0], args[1], args[2]),
        SYS_SCHED_SETAFFINITY => Ok(0),
        SYS_SCHED_GETAFFINITY => sys_getaffinity(args[0], args[1], args[2]),
        SYS_SCHED_SETSCHEDULER => sys_setscheduler(args[0], args[1], args[2]),
        SYS_SCHED_GETSCHEDULER => sys_getscheduler(args[0]),
        SYS_SCHED_SETPARAM => sys_setparam(args[0], args[1]),
        SYS_SCHED_GETPARAM => sys_getparam(args[0], args[1]),
        SYS_SCHED_GET_PRIORITY_MAX => sys_get_priority_max(args[0]),
        SYS_SCHED_GET_PRIORITY_MIN => sys_get_priority_min(args[0]),
        SYS_MADVISE | SYS_MSYNC | SYS_SYNC | SYS_RISCV_FLUSH_ICACHE => Ok(0),
        SYS_GETRANDOM  => sys_getrandom(args[0], args[1]),
        SYS_SOCKETPAIR => crate::net::sys_socketpair(args[0], args[1], args[2], args[3]),

        _ => {
            axlog::warn!("Unimplemented syscall: {} (args: {:?})", sys_num, args);
            Err(AxError::Unsupported)
        }
    };

    match result {
        Ok(val) => {
            axlog::info!("SYSCALL EXIT: sys_num={}, result=Ok({})", sys_num, val);
            val as isize
        }
        Err(e) => {
            axlog::warn!("SYSCALL EXIT: sys_num={}, result=Err({:?})", sys_num, e);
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
fn linux_err(e: LinuxError) -> AxError {
    AxError::from(e)
}

/// Legacy entry point called from trap handler (3 args only).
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
    sys_fork_with_stack(0)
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

fn sys_fork_with_stack(stack: usize) -> AxResult<isize> {
    // 阶段 5：孩子属于"进程"，所以子进程的 `ppid` 是父进程的 TGID（从 worker
    // 线程 fork 出来的孩子，父进程仍然是整个线程组）。资源仍然从调用者自己的
    // PCB 上读：同一线程组的 PCB 共享同一批 `Arc`。
    let parent_pid = current_tgid();
    let parent_pcb = current_pcb();
    let parent = parent_pcb.lock();

    // Allocate a new PID
    let child_pid = process::process_manager().lock().alloc_pid();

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
    {
        let mut parent_aspace = parent.aspace.lock();
        let data_end = core::cmp::max(parent.brk, parent.mmap_top)
            .as_usize()
            .max(0x1_0000);
        // 阶段 8: the program image, the heap and the stack are *shared*
        // copy-on-write -- `fork_cow_range` maps the parent's frames into the
        // child read-only instead of copying every page, and the first store on
        // either side takes a fault and gets a private copy (see
        // `AddrSpace::handle_cow_fault` / `trap::trap_handler`).
        child_aspace.fork_cow_range(
            &mut parent_aspace,
            VirtAddr::from_usize(0x1_0000),
            VirtAddr::from_usize(data_end),
        )?;
        child_aspace.fork_cow_range(
            &mut parent_aspace,
            parent.user_stack_base,
            layout::user_stack_top(),
        )?;
        // Dynamically linked programs keep the interpreter at 0x4000_0000.
        if parent_aspace
            .query(VirtAddr::from_usize(0x4000_0000))
            .is_ok()
        {
            child_aspace.fork_cow_range(
                &mut parent_aspace,
                VirtAddr::from_usize(0x4000_0000),
                VirtAddr::from_usize(0x4100_0000),
            )?;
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
    }

    let mut trap_ctx_bytes = [0u8; core::mem::size_of::<TrapContext>()];
    let cur = crate::task::current_trap_cx_cached();
    unsafe {
        core::ptr::copy_nonoverlapping(
            cur as *const TrapContext as *const u8,
            trap_ctx_bytes.as_mut_ptr(),
            trap_ctx_bytes.len(),
        );
    }
    let trap_ctx = unsafe { &mut *(trap_ctx_bytes.as_mut_ptr() as *mut TrapContext) };
    trap_ctx.x[10] = 0; // child returns 0 from fork()
    if stack != 0 {
        trap_ctx.x[2] = stack;
    }
    child_aspace.write(trap_ctx_vaddr, &trap_ctx_bytes)?;

    let page_table_root = child_aspace.page_table_root().as_usize() as u64;

    // Fork the fd table
    let child_fd_table = parent.fd_table.lock().fork();

    // Create child PCB
    let child_pcb = Arc::new(axstd::sync::Mutex::new(ProcessControlBlock {
        pid: child_pid,
        // A forked child is a brand-new process: it leads its own thread group.
        tgid: child_pid,
        ppid: parent_pid,
        state: ProcessState::Ready,
        exit_code: 0,
        exit_signal: 0,
        aspace: Arc::new(axstd::sync::Mutex::new(child_aspace)),
        user_stack_base: parent.user_stack_base,
        user_stack_size: parent.user_stack_size,
        heap_base: parent.heap_base,
        brk: parent.brk,
        mmap_top: parent.mmap_top,
        // 阶段 6：a forked child starts with no tid word to clear (Linux resets
        // `clear_child_tid` in `copy_process()` as well).
        clear_child_tid: 0,
        fd_table: Arc::new(axstd::sync::Mutex::new(child_fd_table)),
        cwd: Arc::new(axstd::sync::Mutex::new(parent.cwd.lock().clone())),
        exe_path: Arc::new(axstd::sync::Mutex::new(parent.exe_path.lock().clone())),
        argv: Arc::new(axstd::sync::Mutex::new(parent.argv.lock().clone())),
        children: Arc::new(axstd::sync::Mutex::new(Vec::new())),
        thread_group: Arc::new(axstd::sync::Mutex::new(process::ThreadGroup::new_child(
            child_pid, parent_pgid, parent_sid,
        ))),
        page_table_root: Arc::new(axstd::sync::Mutex::new(page_table_root)),
        signal_actions: Arc::new(axstd::sync::Mutex::new(*parent.signal_actions.lock())),
        signal_mask: Arc::new(axstd::sync::Mutex::new(parent.signal_mask.lock().clone())),
        pending_signals: Arc::new(axstd::sync::Mutex::new(axtask::SigSet::new())),
        sig_stack: Arc::new(axstd::sync::Mutex::new(*parent.sig_stack.lock())),
        wait_queue: Arc::new(axtask::WaitQueue::new()),
        capture_output: false,
        output_buf: Arc::new(axstd::sync::Mutex::new(alloc::vec::Vec::new())),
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
            // address space and sret to user mode, where fork() returns 0.
            #[cfg(target_arch = "riscv64")]
            crate::trap::trap_return();

            // LoongArch: TODO - implement trap_return for LA64
            #[cfg(not(target_arch = "riscv64"))]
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
    axtask::spawn_task(child_task);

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
    const CLONE_PARENT_SETTID: usize = 0x0010_0000;
    const CLONE_CHILD_CLEARTID: usize = 0x0020_0000;
    const CLONE_CHILD_SETTID: usize = 0x0100_0000;
    const CLONE_SETTLS: usize = 0x0008_0000;

    // `CLONE_THREAD` only makes sense with a shared address space (Linux
    // requires `CLONE_VM` as well), so treat it as implying `CLONE_VM`.
    let is_thread = flags & CLONE_THREAD as usize != 0;
    if !is_thread && flags & CLONE_VM as usize == 0 {
        return sys_fork_with_stack(stack);
    }

    // Thread-like clone: share the address space, fd table and cwd.
    let parent_pcb = current_pcb();
    let parent = parent_pcb.lock();
    let child_pid = process::process_manager().lock().alloc_pid();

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
                child_pid, pgid, sid,
            ))),
        )
    };

    let shared_aspace = parent.aspace.clone();
    let mut aspace = shared_aspace.lock();

    // Each thread needs its own trap-context page inside the shared space.
    let tc_addr = VirtAddr::from_usize(0x3F80_0000 - (child_pid & 0x7ff) * 0x1000);
    aspace.map_alloc(
        tc_addr,
        4096,
        axhal::paging::MappingFlags::READ
            | axhal::paging::MappingFlags::WRITE
            | axhal::paging::MappingFlags::USER,
        true,
    )?;

    let mut ctx_bytes = [0u8; core::mem::size_of::<TrapContext>()];
    let cur = crate::task::current_trap_cx_cached();
    unsafe {
        core::ptr::copy_nonoverlapping(
            cur as *const TrapContext as *const u8,
            ctx_bytes.as_mut_ptr(),
            ctx_bytes.len(),
        );
    }
    unsafe {
        let ctx = &mut *(ctx_bytes.as_mut_ptr() as *mut TrapContext);
        ctx.x[10] = 0; // clone() returns 0 in the child
        if stack != 0 {
            ctx.x[2] = stack;
        }
        if flags & CLONE_SETTLS != 0 {
            ctx.x[4] = tls;
        }
    }
    aspace.write(tc_addr, &ctx_bytes)?;

    if flags & CLONE_PARENT_SETTID != 0 && ptid != 0 {
        aspace.write(VirtAddr::from_usize(ptid), &(child_pid as u32).to_le_bytes())?;
    }
    if flags & (CLONE_CHILD_SETTID | CLONE_CHILD_CLEARTID) != 0 && ctid != 0 {
        aspace.write(
            VirtAddr::from_usize(ctid),
            &(child_pid as u32).to_le_bytes(),
        )?;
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
        user_stack_base: parent.user_stack_base,
        user_stack_size: parent.user_stack_size,
        heap_base: parent.heap_base,
        brk: parent.brk,
        mmap_top: parent.mmap_top,
        // 阶段 6：`CLONE_CHILD_CLEARTID` 让内核记住"线程退出时要清零的地址"，
        // 这就是 `pthread_join()` 睡觉的那个 tid 字；`CLONE_CHILD_SETTID` 只是
        // 现在把 TID 写进去（上面已经写过）。两个标志都没带 -> 退出时无事可做。
        clear_child_tid: if flags & CLONE_CHILD_CLEARTID != 0 { ctid } else { 0 },
        // 阶段 7：只有 `CLONE_FILES` 才共享 fd 表。共享地址空间但不带
        // `CLONE_FILES` 的 clone 也必须有自己的一份**拷贝**：
        // 否则子进程 `close()` 一个 socket 会把父进程的同一个描述符一起关掉，
        // 子进程 `execve()` 的 CLOEXEC 也会清掉父进程表里的描述符。
        fd_table: if flags & CLONE_FILES as usize != 0 {
            parent.fd_table.clone()
        } else {
            Arc::new(axstd::sync::Mutex::new(parent.fd_table.lock().fork()))
        },
        cwd: parent.cwd.clone(),
        exe_path: parent.exe_path.clone(),
        argv: parent.argv.clone(),
        children: Arc::new(axstd::sync::Mutex::new(Vec::new())),
        thread_group: thread_group.clone(),
        page_table_root: parent.page_table_root.clone(),
        // 阶段 5：信号处理表（`signal_actions`）在线程组内是共享的（Linux 的
        // `CLONE_SIGHAND` 语义），信号屏蔽字、待处理信号和信号栈仍然是每个线程
        // 自己的。
        signal_actions: parent.signal_actions.clone(),
        signal_mask: Arc::new(axstd::sync::Mutex::new(parent.signal_mask.lock().clone())),
        pending_signals: Arc::new(axstd::sync::Mutex::new(axtask::SigSet::new())),
        sig_stack: Arc::new(axstd::sync::Mutex::new(process::SigStackInfo::default())),
        // 线程共享 leader 的等待队列：`mark_exited` 唤醒的是父进程（TGID）挂在
        // leader PCB 上的那个队列，组里任何一个线程在 `wait4()` 里睡觉都要能被
        // 同一次 `notify_all()` 叫醒。
        wait_queue: if is_thread {
            parent.wait_queue.clone()
        } else {
            Arc::new(axtask::WaitQueue::new())
        },
        capture_output: parent.capture_output,
        output_buf: parent.output_buf.clone(),
    }));
    process::process_manager().lock().add(child_pcb);
    let parent_tgid = parent.tgid;
    drop(parent);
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
                let cx = crate::task::current_trap_cx_cached();
                axlog::warn!(
                    "[dbg] thread {} entered: sepc={:#x} sp={:#x} ra={:#x} tp={:#x} sstatus={:?}",
                    pid_for_task, cx.sepc, cx.x[2], cx.x[1], cx.x[4], cx.sstatus
                );
            }
            #[cfg(target_arch = "riscv64")]
            crate::trap::trap_return();
            #[cfg(not(target_arch = "riscv64"))]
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
    axtask::spawn_task(task);

    Ok(child_pid as isize)
}

fn read_cstr_array(
    guard: &axstd::sync::MutexGuard<'_, ProcessControlBlock>,
    ptr: usize,
    limit: usize,
) -> AxResult<Vec<String>> {
    let mut out = Vec::new();
    if ptr == 0 {
        return Ok(out);
    }
    for i in 0..limit {
        let mut raw = [0u8; 8];
        guard
            .aspace
            .lock()
            .read(VirtAddr::from_usize(ptr + i * 8), &mut raw)?;
        let p = u64::from_le_bytes(raw) as usize;
        if p == 0 {
            break;
        }
        out.push(read_user_string(guard, p, 4096)?);
    }
    Ok(out)
}

fn push_stack_bytes(aspace: &mut axmm::AddrSpace, sp: &mut usize, data: &[u8]) -> AxResult<usize> {
    *sp -= data.len();
    aspace.write(VirtAddr::from_usize(*sp), data)?;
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

    // AT_RANDOM: 16 bytes from the kernel RNG.
    sp -= 16;
    let mut rnd = [0u8; 16];
    let mut state = RNG_STATE.load(Ordering::Relaxed)
        ^ axhal::time::monotonic_time().as_nanos() as u64;
    for chunk in rnd.chunks_mut(8) {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        chunk.copy_from_slice(&state.to_le_bytes());
    }
    let random_addr = sp;
    aspace.write(VirtAddr::from_usize(sp), &rnd)?;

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
    aspace.write(VirtAddr::from_usize(sp), &bytes)?;
    Ok(sp)
}

fn find_executable(resolved: &memfs::ResolvedPath, envp: &[String]) -> Option<(String, Vec<u8>)> {
    let path = resolved.name.as_str();
    if let Some(data) = resolved.file_system.read_all(path) {
        return Some((String::from(path), data));
    }
    if path.contains('/') {
        return None;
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
        if let Some(data) = memfs::read_all(&cand) {
            return Some((cand, data));
        }
    }
    None
}

/// Locate the ELF interpreter.  The competition disk keeps glibc/musl DSOs
/// under `/glibc/lib` and `/musl/lib` instead of the literal `/lib` recorded
/// in PT_INTERP, so search both layouts.
fn find_loader(interp: &str) -> Option<Vec<u8>> {
    if let Some(d) = memfs::read_all(interp) {
        return Some(d);
    }
    let base = interp.rsplit('/').next().unwrap_or(interp);
    for dir in ["/glibc/lib", "/musl/lib", "/lib", "/usr/lib", "/lib64"] {
        let p = alloc::format!("{}/{}", dir, base);
        if let Some(d) = memfs::read_all(&p) {
            return Some(d);
        }
    }
    None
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
        true,
    )?;

    let main_type = crate::elf_loader::elf_type(elf_data)?;
    let main_bias = if main_type == 3 { 0x1_0000 } else { 0 };
    let main_img = crate::elf_loader::load_elf_image(elf_data, aspace, main_bias)?;

    let (entry, interp_base) = if let Some(interp) = main_img.interp.clone() {
        let interp_data = find_loader(&interp).ok_or(AxError::NotFound)?;
        let itype = crate::elf_loader::elf_type(&interp_data)?;
        let ibias = if itype == 3 { 0x4000_0000 } else { 0 };
        let img = crate::elf_loader::load_elf_image(&interp_data, aspace, ibias)?;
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
    let pcb = current_pcb();
    let (path, argv, envp) = {
        let guard = pcb.lock();
        (
            read_user_string(&guard, path_ptr, 4096)?,
            read_cstr_array(&guard, argv_ptr, 256)?,
            read_cstr_array(&guard, envp_ptr, 256)?,
        )
    };
    let path = resolve_at(AT_FDCWD as usize, &path)?;
    let (path, elf_data) = find_executable(&path, &envp).ok_or(AxError::NotFound)?;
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
        true,
    )?;

    let main_type = crate::elf_loader::elf_type(&elf_data)?;
    let main_bias = if main_type == 3 { 0x1_0000 } else { 0 };
    let main_img = crate::elf_loader::load_elf_image(&elf_data, &mut new_aspace, main_bias)?;

    let (entry_point, interp_base) = if let Some(interp) = main_img.interp.clone() {
        let interp_data = find_loader(&interp).ok_or(AxError::NotFound)?;
        let itype = crate::elf_loader::elf_type(&interp_data)?;
        let ibias = if itype == 3 { 0x4000_0000 } else { 0 };
        let img = crate::elf_loader::load_elf_image(&interp_data, &mut new_aspace, ibias)?;
        axlog::info!("execve: interpreter {} at bias={:#x}", interp, ibias);
        (img.entry, ibias)
    } else {
        (main_img.entry, 0)
    };

    let stack_sp = build_initial_stack(
        &mut new_aspace,
        &argv,
        &envp,
        &path,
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
    let sigreturn_code: [u8; 8] = [
        0x93, 0x08, 0xb0, 0x08, // li a7, 139
        0x73, 0x00, 0x00, 0x00, // ecall
    ];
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

    {
        let mut guard = pcb.lock();
        guard.aspace.lock().clear();
        *guard.aspace.lock() = new_aspace;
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
        *guard.exe_path.lock() = path;
        *guard.argv.lock() = argv;

        // 阶段 7 (1/2)：CLOEXEC。`close_on_exec()` 覆盖文件、pipe 端、socketpair
        // 端和 socket —— 它们都在同一张 fd 表里。
        let closed = guard.fd_table.lock().close_on_exec();
        if closed != 0 {
            crate::trace_log!("execve: closed {} close-on-exec descriptor(s)", closed);
        }

        // 阶段 7 (2/2)：复位信号状态（POSIX `execve()` / Linux
        // `begin_new_exec()`）：
        //   * 被捕获的信号回到 `SIG_DFL`，`SIG_IGN` 保持忽略（Linux 如此）；
        //   * `sa_flags` / `sa_mask` / `sa_restorer` 一并清零，否则新程序会继承
        //     旧映像的 `SA_SIGINFO` 语义和 restorer 地址（那个地址已经不在新的
        //     地址空间里了）；
        //   * 信号栈复位为 `SS_DISABLE`：旧程序的栈随旧地址空间一起消失了；
        //   * 待处理信号丢弃：它们的处理函数属于旧映像，留着只会在新程序里以默认
        //     动作杀掉它（POSIX 同样要求丢弃）。
        // 信号屏蔽字（`signal_mask`）跨 exec 保留，这是 POSIX 的规定。
        {
            let mut actions = guard.signal_actions.lock();
            for action in actions.iter_mut() {
                let ignored = action.handler == 1; // SIG_IGN
                *action = process::SigAction::default();
                if ignored {
                    action.handler = 1;
                }
            }
        }
        *guard.sig_stack.lock() = process::SigStackInfo::default();
        guard.pending_signals.lock().clear();
    }

    // The new address space maps the trap-context page at the default
    // location again; tell this task (and only this task) about it.
    crate::task::set_current_trap_ctx_vaddr(layout::trap_context_base());

    crate::trap::trap_return();
}

/// Find an exited (zombie) child of the current process.
///
/// The selector follows `wait4(2)`:
///
/// * `pid > 0` -- exactly that child;
/// * `pid == -1` -- any child;
/// * `pid == 0` -- any child in the **caller's process group** (阶段 8);
/// * `pid < -1` -- any child in the **process group `-pid`** (阶段 8).
///
/// Returns `Err(ECHILD)` when the requested `pid` is not a child of ours.
fn find_exited_child(parent_pid: Pid, pid: i32) -> AxResult<Option<(Pid, i32, usize)>> {
    let pm = process::process_manager().lock();
    if pid > 0 {
        let child_pid = pid as Pid;
        // A specific pid that we do not know is `ECHILD`; a known pid that is
        // not one of our children is `ECHILD` as well.
        let child = pm
            .get(child_pid)
            .ok_or_else(|| linux_err(LinuxError::ECHILD))?;
        {
            let guard = child.lock();
            // 阶段 5：线程不是可等待的孩子。若 `pid` 指向组内某个线程，直接
            // `ECHILD`，否则 `wait4()` 会一直睡下去（永远不会有这样的僵尸）。
            if guard.ppid != parent_pid || guard.tgid != guard.pid {
                return Err(linux_err(LinuxError::ECHILD));
            }
        }
        Ok(pm.find_zombie_child_of(parent_pid, child_pid))
    } else if pid == 0 {
        // "Any child that is in the caller's process group".
        let pgid = pm
            .group_of(parent_pid)
            .map(|(pgid, _)| pgid)
            .ok_or_else(|| linux_err(LinuxError::ECHILD))?;
        Ok(pm.find_zombie_child_in_pgroup(parent_pid, pgid))
    } else if pid == -1 {
        Ok(pm.find_zombie_child(parent_pid))
    } else {
        Ok(pm.find_zombie_child_in_pgroup(parent_pid, (-pid) as Pid))
    }
}

/// `true` if a child matching the `wait4` selector [`find_exited_child`] uses has
/// already exited (and is therefore reapable).
fn has_exited_child(parent_pid: Pid, pid: i32) -> bool {
    matches!(find_exited_child(parent_pid, pid), Ok(Some(_)))
}

/// sys_waitpid / sys_wait4: Wait for a child process to change state.
///
/// This really blocks: the current task sleeps on the PCB's wait queue and is
/// woken by [`process::on_process_exit`] (which calls [`process::mark_exited`])
/// when one of its children exits, instead of yielding in a busy loop. The
/// wakeup cannot be lost because the exiting child records
/// [`ProcessState::Exited`] *before* it notifies, and the condition handed to
/// `wait_until()` is re-evaluated under the wait-queue lock.
///
/// The `status` written to user space follows the `wait(2)` encoding, see
/// [`process::encode_wait_status`]:
/// * normal exit -> `WIFEXITED(status)` is true;
/// * killed by a signal -> `WIFSIGNALED(status)` is true and `WTERMSIG`
///   returns the signal number.
///
/// # Arguments
/// * `pid` - PID to wait for (-1 for any child, >0 for specific child)
/// * `status_ptr` - Pointer to store the status in user space
/// * `options` - Wait options (WNOHANG, etc.)
fn sys_waitpid(pid: i32, status_ptr: usize, options: i32) -> AxResult<isize> {
    /// Return immediately if no child has exited.
    const WNOHANG: i32 = 1;

    // 阶段 5：孩子挂在"进程"（线程组）上，所以按 TGID 过滤；从某个 worker
    // 线程调用 `wait4()` 也能等到自己进程的孩子。
    let my_pid = current_tgid();
    // 阶段 0：观测等待开始
    crate::trace_log!(
        "wait4: pid{} waiting child={} status_ptr={:#x} options={:#x}",
        my_pid, pid, status_ptr, options
    );

    let parent = current_pcb();
    // Clone the queue out of the PCB lock: it must not be held while blocking.
    // 线程组的每个线程共享同一个队列（见 `sys_clone`），所以被 `mark_exited`
    // 唤醒的正是这里睡下去的那个任务。
    let wait_queue = parent.lock().wait_queue.clone();

    loop {
        // 1. A child matching `pid` has already exited -> reap it.
        if let Some((child_pid, exit_code, exit_signal)) = find_exited_child(my_pid, pid)? {
            // Report the status in the wait(2) encoding (WIFEXITED /
            // WIFSIGNALED). The PCB lock is dropped again right away: `reap()`
            // below takes the very same lock.
            if status_ptr != 0 {
                let status_val = process::encode_wait_status(exit_code, exit_signal);
                let parent_guard = parent.lock();
                write_user_u32(&parent_guard, status_ptr, status_val)?;
                drop(parent_guard);
            }

            // Reap: detach from our children list and drop the PCB, which
            // frees the child's address space, fd table, ... A zombie that is
            // never reaped would leak for the rest of the run. 阶段 5：回收的是
            // 整个线程组 —— leader 加上它那些已经退出的线程。
            {
                let mut pm = process::process_manager().lock();
                pm.reap(child_pid);
                pm.reap_thread_zombies(child_pid, None);
            }

            // 阶段 0：观测回收结果
            crate::trace_log!(
                "wait4: pid{} reaped child={} exit_code={} sig={} status={:#x} -> ret={}",
                my_pid, child_pid, exit_code, exit_signal,
                process::encode_wait_status(exit_code, exit_signal), child_pid
            );

            return Ok(child_pid as isize);
        }

        // 2. No children at all -> ECHILD, nothing can ever wake us up.
        //    Checked before WNOHANG so that "no children" is reported as an
        //    error even when the caller asked not to block (like Linux).
        if !process::process_manager().lock().has_children(my_pid) {
            crate::trace_log!("wait4: pid{} has no children -> ECHILD", my_pid);
            return Err(linux_err(LinuxError::ECHILD));
        }

        // 3. WNOHANG: return immediately, a child exists but has not exited.
        if options & WNOHANG != 0 {
            crate::trace_log!("wait4: pid{} no zombie child, WNOHANG -> ret=0", my_pid);
            return Ok(0);
        }

        // 4. Sleep until a child exits (or our children disappear). Any child
        //    exit wakes us up; the loop re-checks the `pid` filter above.
        crate::trace_log!("wait4: pid{} blocking on wait queue", my_pid);
        wait_queue.wait_until(|| {
            // 阶段 8: the predicate uses the same selector as the reaping step,
            // so a zombie we are *not* waiting for cannot make us spin here.
            has_exited_child(my_pid, pid)
                || !process::process_manager().lock().has_children(my_pid)
        });
        crate::trace_log!("wait4: pid{} woken up, re-checking", my_pid);
    }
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
/// 阶段 5：先把整个线程组标记为"必须退出"（`process::request_group_exit`），
/// 这同时替 leader 记下退出码并唤醒父进程；然后调用者自己退出。组内其它线程
/// 在下次经过 trap handler 时被 [`crate::task::pending_group_exit_code`] 拦下并
/// 退出（见 `trap::trap_handler`）。卡在阻塞式系统调用里的线程要等它返回内核
/// 才能察觉，这是本实现的已知限制。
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
    let caller = current_tgid();
    let target = if pid == 0 { caller } else { pid };

    let target_pcb = process::process_manager()
        .lock()
        .get(target)
        .ok_or(AxError::NoSuchProcess)?;
    let (target_tgid, target_ppid, target_pgid, target_sid) = {
        let guard = target_pcb.lock();
        let group = guard.thread_group.lock();
        (guard.tgid, guard.ppid, group.pgid, group.sid)
    };

    // Only itself or one of its (not yet re-parented) children.
    if target_tgid != caller && target_ppid != caller {
        return Err(linux_err(LinuxError::EPERM));
    }

    let new_pgid = if pgid == 0 { target_tgid } else { pgid };

    // A session leader is the leader of its process group by definition; moving
    // it elsewhere would tear it out of its own session.
    if target_tgid == target_sid && target_pgid == target_sid {
        return Err(linux_err(LinuxError::EPERM));
    }

    // The destination group must already exist in the same session. Joining a
    // group that the target itself is about to create is of course fine.
    if new_pgid != target_pgid && new_pgid != target_tgid {
        let pm = process::process_manager().lock();
        if !pm.pgroup_in_session(new_pgid, target_sid) {
            return Err(linux_err(LinuxError::EPERM));
        }
    }

    target_pcb.lock().thread_group.lock().pgid = new_pgid;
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
    let group = pcb.lock().thread_group.clone();
    let mut group = group.lock();
    if group.pgid == tgid {
        return Err(linux_err(LinuxError::EPERM));
    }
    group.sid = tgid;
    group.pgid = tgid;
    crate::trace_log!("setsid: pid{} is now session leader", tgid);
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
const MAP_FIXED_NOREPLACE: usize = 0x100000;

/// mprotect prot constants (Linux ABI)
const PROT_READ: usize = 0x1;
const PROT_WRITE: usize = 0x2;
const PROT_EXEC: usize = 0x4;
const PROT_NONE: usize = 0x0;

/// sys_brk: Change the program break.
///
/// If `addr` is 0, return the current brk.
/// If `addr` is positive, set the brk to that address.
/// Actually allocates physical pages for the new heap area.
fn sys_brk(addr: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let mut pcb_guard = pcb.lock();

    if addr == 0 {
        return Ok(pcb_guard.brk.as_usize() as isize);
    }

    let new_brk = VirtAddr::from_usize(addr);
    let old_brk = pcb_guard.brk;

    // Only allow increasing brk
    if new_brk > old_brk {
        // Grow the heap. The new range is mapped *without* physical pages so
        // that a large `brk()` reservation (glibc asks for the whole arena at
        // once) does not have to fit into RAM; the pages are allocated on the
        // first touch by the page-fault handler.
        let start = old_brk.align_up_4k();
        let end = new_brk.align_up_4k();
        if start < end {
            let mut aspace = pcb_guard.aspace.lock();
            // Check if the region is already usable as heap. A range that is
            // only *readable* is not good enough: it may be a loader
            // reservation (`mmap(NULL)` for a shared library) that happens to
            // sit in the way, and silently keeping it would turn the first
            // store into a SIGSEGV. In that case drop it and map real heap.
            if !aspace.can_access_range(
                start,
                end - start,
                axhal::paging::MappingFlags::READ | axhal::paging::MappingFlags::WRITE,
            ) {
                let _ = aspace.unmap(start, end - start);
                aspace.map_alloc(
                    start,
                    end - start,
                    axhal::paging::MappingFlags::READ
                        | axhal::paging::MappingFlags::WRITE
                        | axhal::paging::MappingFlags::USER,
                    false, // pages are populated on demand
                )?;
            }
        }
        pcb_guard.brk = new_brk;
        if new_brk > pcb_guard.mmap_top {
            pcb_guard.mmap_top = new_brk;
        }
    }
    Ok(pcb_guard.brk.as_usize() as isize)
}

/// sys_mmap: Map memory into the process address space.
///
/// Supports:
/// - MAP_ANONYMOUS: anonymous mapping (no file backing)
/// - MAP_FIXED: map at exact address (unmap existing first)
/// - MAP_PRIVATE/MAP_SHARED: semantics (both treated as private for now)
/// - File mapping via fd (reads file content into mapped pages)
fn sys_mmap(
    addr: usize,
    length: usize,
    prot: usize,
    flags: usize,
    fd: usize,
    offset: usize,
) -> AxResult<isize> {
    if length == 0 {
        return Err(AxError::InvalidInput);
    }

    let is_anonymous = (flags & MAP_ANONYMOUS) != 0;
    let is_fixed = (flags & MAP_FIXED) != 0;
    let _is_shared = (flags & MAP_SHARED) != 0;
    let _is_private = (flags & MAP_PRIVATE) != 0;

    let pcb = current_pcb();
    let mut pcb_guard = pcb.lock();

    let mut map_flags = axhal::paging::MappingFlags::empty();
    if prot & PROT_READ != 0 { map_flags |= MappingFlags::READ; }
    if prot & PROT_WRITE != 0 { map_flags |= MappingFlags::WRITE; }
    if prot & PROT_EXEC != 0 { map_flags |= MappingFlags::EXECUTE; }
    // If no prot specified, at least allow READ
    if map_flags.is_empty() {
        map_flags = MappingFlags::READ;
    }
    // Anonymous/file mappings are user mappings.
    map_flags |= MappingFlags::USER;

    let aligned_length = memory_addr::align_up_4k(length);

    let start = if is_fixed && addr != 0 {
        // MAP_FIXED: unmap existing mapping at this address first
        let start = VirtAddr::from_usize(addr).align_down_4k();
        let mut aspace = pcb_guard.aspace.lock();
        // Try to unmap existing region (ignore error if not mapped)
        let _ = aspace.unmap(start, aligned_length);
        start
    } else {
        let aspace = pcb_guard.aspace.lock();
        let arena_base = layout::user_mmap_base();
        let arena_top = layout::user_mmap_top();
        let limit_from = |from: VirtAddr| {
            memory_addr::VirtAddrRange::from_start_size(
                from,
                arena_top.as_usize() - from.as_usize(),
            )
        };
        // The hint is only advisory. Honor it when it lies inside the arena
        // *and* the whole range is really free -- `can_access_range()` is not a
        // "is this free?" test (an existing writable area satisfies it), so the
        // free-area search has to confirm it.
        let hint = if addr != 0 {
            VirtAddr::from_usize(addr).align_down_4k()
        } else {
            arena_base
        };
        let hint_usable = hint.as_usize() >= arena_base.as_usize()
            && hint.as_usize() + aligned_length <= arena_top.as_usize();
        let from_hint = if hint_usable {
            aspace
                .find_free_area(hint, aligned_length, limit_from(hint))
                .filter(|&a| a == hint)
        } else {
            None
        };
        // Otherwise search the arena, above the highest mapping handed out so far.
        let arena_start = core::cmp::max(arena_base, pcb_guard.mmap_top);
        from_hint
            .or_else(|| {
                aspace.find_free_area(arena_start, aligned_length, limit_from(arena_start))
            })
            .ok_or(AxError::NoMemory)?
    };

    // Perform the mapping. Anonymous regions are mapped *without* physical
    // pages (like Linux): the pages are handed out on the first access, which
    // keeps a large `malloc()`/thread-stack reservation from failing just
    // because the whole range does not fit into RAM at once. File-backed
    // mappings are populated eagerly because the file contents are copied in
    // below.
    let populate = !is_anonymous;
    let mut aspace = pcb_guard.aspace.lock();
    aspace.map_alloc(start, aligned_length, map_flags, populate)?;
    let map_end = start + aligned_length;

    // File-backed mapping: copy the requested file range into the pages.
    if !is_anonymous {
        if fd == !0usize {
            return Err(AxError::BadFileDescriptor);
        }
        let entry = pcb_guard
            .fd_table
            .lock()
            .get(fd)
            .cloned()
            .ok_or(AxError::BadFileDescriptor)?;
        if !matches!(entry.kind, FdKind::File) {
            return Err(AxError::InvalidInput);
        }
        let file = entry.file_system.read_all(&entry.path).ok_or(AxError::NotFound)?;
        if offset < file.len() {
            let n = aligned_length.min(file.len() - offset);
            aspace.write(start, &file[offset..offset + n])?;
        }
    }
    drop(aspace);
    if map_end > pcb_guard.mmap_top {
        pcb_guard.mmap_top = map_end;
    }

    axlog::debug!(
        "mmap: addr={:#x} -> {:#x}, len={:#x}, prot={}, flags={}, fd={}, offset={:#x}",
        addr, start.as_usize(), aligned_length, prot, flags, fd, offset
    );

    Ok(start.as_usize() as isize)
}

/// sys_munmap: Unmap memory from the process address space.
fn sys_munmap(addr: usize, length: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let pcb_guard = pcb.lock();
    let start = VirtAddr::from_usize(addr).align_down_4k();
    let aligned_length = memory_addr::align_up_4k(length);
    pcb_guard.aspace.lock().unmap(start, aligned_length)?;
    axlog::debug!("munmap: addr={:#x}, len={:#x}", start.as_usize(), aligned_length);
    Ok(0)
}

/// sys_mprotect: Set protection on a region of memory.
///
/// Changes the protection flags for the memory pages in the specified range.
fn sys_mprotect(addr: usize, length: usize, prot: usize) -> AxResult<isize> {
    if length == 0 {
        return Err(AxError::InvalidInput);
    }

    let pcb = current_pcb();
    let pcb_guard = pcb.lock();
    let start = VirtAddr::from_usize(addr).align_down_4k();
    let aligned_length = memory_addr::align_up_4k(length);

    let mut map_flags = axhal::paging::MappingFlags::empty();
    if prot & PROT_READ != 0 { map_flags |= MappingFlags::READ; }
    if prot & PROT_WRITE != 0 { map_flags |= MappingFlags::WRITE; }
    if prot & PROT_EXEC != 0 { map_flags |= MappingFlags::EXECUTE; }
    map_flags |= MappingFlags::USER;

    let mut aspace = pcb_guard.aspace.lock();
    aspace.protect(start, aligned_length, map_flags)?;

    axlog::debug!(
        "mprotect: addr={:#x}, len={:#x}, prot={} -> flags={:?}",
        start.as_usize(), aligned_length, prot, map_flags
    );

    Ok(0)
}

// ============================================================
// I/O syscalls
// ============================================================

/// Copy a user buffer into kernel memory.
fn read_user_vec(
    pcb_guard: &axstd::sync::MutexGuard<'_, ProcessControlBlock>,
    ptr: usize,
    len: usize,
) -> AxResult<Vec<u8>> {
    if len == 0 {
        return Ok(Vec::new());
    }
    let mut buf = alloc::vec![0u8; len];
    pcb_guard
        .aspace
        .lock()
        .read(VirtAddr::from_usize(ptr), &mut buf)?;
    Ok(buf)
}

fn write_user_bytes(
    pcb_guard: &axstd::sync::MutexGuard<'_, ProcessControlBlock>,
    ptr: usize,
    data: &[u8],
) -> AxResult<()> {
    pcb_guard
        .aspace
        .lock()
        .write(VirtAddr::from_usize(ptr), data)?;
    Ok(())
}

/// Fetch the fd table entry, dropping the PCB lock afterwards.
fn fd_entry_of(fd: usize) -> AxResult<crate::process::FdEntry> {
    let pcb = current_pcb();
    let guard = pcb.lock();
    let entry = guard.fd_table.lock().get(fd).cloned();
    entry.ok_or(AxError::BadFileDescriptor)
}

// RV64 pollfd is an i32 fd followed by two 16-bit event masks.
const POLLFD_SIZE: usize = 8;
const POLL_READ: u16 = SocketPoll::READ as u16;
const POLL_WRITE: u16 = SocketPoll::WRITE as u16;
const POLLERR: u16 = SocketPoll::ERROR as u16;
const POLLHUP: u16 = SocketPoll::HANG_UP as u16;
const POLLNVAL: u16 = 0x0020;

fn poll_pipe_read(pipe: &process::MemPipe) -> u16 {
    let mut events = 0;
    if !pipe.buffer.lock().is_empty() {
        events |= POLL_READ;
    }
    if pipe.writers.load(Ordering::Acquire) == 0 {
        events |= POLLHUP;
    }
    events
}

fn poll_file(kind: &FdKind) -> u16 {
    match kind {
        FdKind::File | FdKind::Dir | FdKind::Null | FdKind::Zero => POLL_READ | POLL_WRITE,
        FdKind::Stdin => 0, // The console read path has no readiness query yet.
        FdKind::Epoll(_) => POLLERR, // Polling an epoll instance is not implemented.
        FdKind::Stdout | FdKind::StdErr => POLL_WRITE,
        FdKind::PipeRead(pipe) => poll_pipe_read(pipe),
        FdKind::PipeWrite(pipe) if pipe.readers.load(Ordering::Acquire) == 0 => POLLERR,
        FdKind::PipeWrite(_) => POLL_WRITE,
        FdKind::SocketPair { rx, tx } => {
            let mut events = poll_pipe_read(rx);
            if tx.readers.load(Ordering::Acquire) != 0 {
                events |= POLL_WRITE;
            }
            events
        }
    }
}

fn poll_fd(
    table: &Mutex<FdTable>,
    fd: i32,
    requested: u16,
    network_available: &mut Option<bool>,
) -> u16 {
    if fd < 0 {
        return 0;
    }
    let fd = fd as usize;
    let (socket, kind) = {
        let table = table.lock();
        (table.get_socket(fd).cloned(), table.get(fd).map(|entry| entry.kind.clone()))
    };
    if let Some(socket) = socket {
        if !*network_available.get_or_insert_with(|| crate::net::poll_interfaces().is_ok()) {
            return POLLERR;
        }
        socket.poll().map_or(POLLERR, |status| status.events(requested as u32) as u16)
    } else {
        let available = kind.as_ref().map_or(POLLNVAL, poll_file);
        available & (requested | POLLERR | POLLHUP | POLLNVAL)
    }
}

/// Poll for readiness with a relative monotonic timeout.
fn sys_ppoll(
    fds_ptr: usize,
    nfds: usize,
    timeout_ptr: usize,
    sigmask_ptr: usize,
    sigset_size: usize,
) -> AxResult<isize> {
    if nfds > process::MAX_FD {
        return Err(AxError::InvalidInput);
    }
    if sigmask_ptr != 0 {
        if sigset_size != 8 {
            return Err(AxError::InvalidInput);
        }
        // Signal masking and ppoll restart must be atomic. Use the current
        // thread mask until the temporary-mask path can preserve that rule.
        return Err(AxError::OperationNotSupported);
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
    let (table, mut fds) = {
        let guard = pcb.lock();
        let fds = read_user_vec(&guard, fds_ptr, nbytes).map_err(|_| AxError::BadAddress)?;
        (guard.fd_table.clone(), fds)
    };
    let result = loop {
        let mut ready = 0;
        let mut network_available = None;
        for entry in fds.chunks_exact_mut(POLLFD_SIZE) {
            let fd = i32::from_le_bytes(entry[..4].try_into().unwrap());
            let requested = u16::from_le_bytes(entry[4..6].try_into().unwrap());
            let events = poll_fd(&table, fd, requested, &mut network_available);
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

        // Check state at each timer tick since the socket and pipe paths do
        // not yet have a shared readiness wait queue.
        let elapsed = axhal::time::monotonic_time().saturating_sub(started);
        let tick = core::time::Duration::from_nanos(crate::timer::TICK_INTERVAL_NANOS);
        let sleep = timeout.map_or(tick, |limit| tick.min(limit.saturating_sub(elapsed)));
        if sleep.is_zero() {
            break Ok(0);
        }
        axtask::sleep(sleep);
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
const EPOLL_SOCKET_EVENTS: u32 =
    SocketPoll::READ | SocketPoll::WRITE | SocketPoll::ERROR | SocketPoll::HANG_UP;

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
        O_RDWR | flags,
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
    let (epoll, socket) = {
        let guard = pcb.lock();
        let table = guard.fd_table.lock();
        let epoll = epoll_from_table(&table, epfd as usize)?;
        let socket = match table.get_socket(fd as usize) {
            Some(socket) => Arc::clone(socket),
            None => match table.get(fd as usize) {
                None => return Err(AxError::BadFileDescriptor),
                Some(entry) => match &entry.kind {
                    FdKind::Epoll(target) if Arc::ptr_eq(&epoll, target) => {
                        return Err(AxError::InvalidInput);
                    }
                    FdKind::Epoll(_) => return Err(AxError::OperationNotSupported),
                    _ => return Err(linux_err(LinuxError::EPERM)),
                },
            },
        };
        (epoll, socket)
    };

    if op == EPOLL_CTL_DEL {
        epoll.delete(fd as usize, &socket)?;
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
    if events & !EPOLL_SOCKET_EVENTS != 0 {
        return Err(AxError::OperationNotSupported);
    }
    if op == EPOLL_CTL_ADD {
        epoll.add(fd as usize, &socket, events, data)?;
    } else {
        epoll.modify(fd as usize, &socket, events, data)?;
    }
    Ok(0)
}

fn sys_epoll_pwait(
    epfd: i32,
    events_ptr: usize,
    maxevents: i32,
    timeout_ms: i32,
    sigmask_ptr: usize,
    sigset_size: usize,
) -> AxResult<isize> {
    use axhal::paging::MappingFlags;
    let maxevents = usize::try_from(maxevents).map_err(|_| AxError::InvalidInput)?;
    let event_bytes = maxevents.checked_mul(EPOLL_EVENT_SIZE)
        .filter(|&size| size != 0 && size <= i32::MAX as usize)
        .ok_or(AxError::InvalidInput)?;
    if sigmask_ptr != 0 {
        if sigset_size != 8 {
            return Err(AxError::InvalidInput);
        }
        return Err(AxError::OperationNotSupported);
    }
    let timeout = (timeout_ms >= 0).then(|| core::time::Duration::from_millis(timeout_ms as u64));
    let started = axhal::time::monotonic_time();
    let pcb = current_pcb();
    let epoll = {
        let guard = pcb.lock();
        let epoll = epoll_from_table(&guard.fd_table.lock(), epfd as usize)?;
        check_epoll_span(&guard.aspace.lock(), events_ptr, event_bytes)?;
        epoll
    };

    loop {
        let ready = epoll.collect_ready(maxevents)?;
        if !ready.is_empty() {
            let guard = pcb.lock();
            let mut aspace = guard.aspace.lock();
            for (index, event) in ready.iter().enumerate() {
                let ptr = events_ptr + index * EPOLL_EVENT_SIZE;
                let mut raw = [0; EPOLL_EVENT_SIZE];
                raw[..4].copy_from_slice(&event.events.to_le_bytes());
                raw[8..].copy_from_slice(&event.data.to_le_bytes());
                let copied = prepare_epoll_event(&mut aspace, ptr, MappingFlags::WRITE)
                    .and_then(|address| aspace.write(address, &raw).map_err(|_| AxError::BadAddress));
                if let Err(error) = copied {
                    return if index == 0 { Err(error) } else { Ok(index as isize) };
                }
            }
            return Ok(ready.len() as isize);
        }

        let elapsed = axhal::time::monotonic_time().saturating_sub(started);
        let tick = core::time::Duration::from_nanos(crate::timer::TICK_INTERVAL_NANOS);
        let sleep = timeout.map_or(tick, |limit| tick.min(limit.saturating_sub(elapsed)));
        if sleep.is_zero() {
            return Ok(0);
        }
        if crate::task::pending_group_exit_code().is_some()
            || crate::task::has_interrupting_signal()
        {
            return Err(linux_err(LinuxError::EINTR));
        }
        axtask::sleep(sleep);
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

/// sys_read: Read from a file descriptor.
fn sys_read(fd: usize, buf_ptr: usize, count: usize) -> AxResult<isize> {
    let entry = match fd_entry_of(fd) {
        Ok(entry) => entry,
        Err(AxError::BadFileDescriptor) if count == 0 => return Ok(0),
        Err(AxError::BadFileDescriptor) => return crate::net::sys_recv(fd, buf_ptr, count, 0),
        Err(error) => return Err(error),
    };
    if count == 0 && !matches!(entry.kind, FdKind::Stdin | FdKind::Epoll(_)) {
        return Ok(0);
    }

    match entry.kind {
        FdKind::Stdin => {
            check_stdin_read_access(entry.flags)?;
            let mut buffer = [0; CONSOLE_READ_LIMIT];
            let limit = count.min(buffer.len());
            let received = read_console_input(entry.flags, &mut buffer[..limit])?;
            if received > 0 {
                let pcb = current_pcb();
                let guard = pcb.lock();
                write_user_bytes(&guard, buf_ptr, &buffer[..received])?;
            }
            Ok(received as isize)
        }
        FdKind::Dir => Err(AxError::IsADirectory),
        FdKind::PipeRead(pipe) => {
            let data = loop {
                let mut q = pipe.buffer.lock();
                if !q.is_empty() {
                    let mut out = Vec::with_capacity(count.min(q.len()));
                    while out.len() < count {
                        match q.pop_front() {
                            Some(b) => out.push(b),
                            None => break,
                        }
                    }
                    break out;
                }
                if pipe.writers.load(Ordering::Acquire) == 0 {
                    break Vec::new();
                }
                drop(q);
                axtask::yield_now();
            };
            let pcb = current_pcb();
            let guard = pcb.lock();
            write_user_bytes(&guard, buf_ptr, &data)?;
            Ok(data.len() as isize)
        }
        FdKind::PipeWrite(_) => Err(AxError::BadFileDescriptor),
        FdKind::SocketPair { rx, .. } => {
            let data = loop {
                let mut q = rx.buffer.lock();
                if !q.is_empty() {
                    let mut out = Vec::with_capacity(count.min(q.len()));
                    while out.len() < count {
                        match q.pop_front() {
                            Some(b) => out.push(b),
                            None => break,
                        }
                    }
                    break out;
                }
                if rx.writers.load(Ordering::Acquire) == 0 {
                    break Vec::new();
                }
                drop(q);
                axtask::yield_now();
            };
            let pcb = current_pcb();
            let guard = pcb.lock();
            write_user_bytes(&guard, buf_ptr, &data)?;
            Ok(data.len() as isize)
        }
        FdKind::Stdout | FdKind::StdErr => Err(AxError::BadFileDescriptor),
        FdKind::Epoll(_) => Err(AxError::InvalidInput),
        FdKind::Null => Ok(0),
        FdKind::Zero => {
            let pcb = current_pcb();
            let guard = pcb.lock();
            let zeros = alloc::vec![0u8; count];
            write_user_bytes(&guard, buf_ptr, &zeros)?;
            Ok(count as isize)
        }
        FdKind::File => {
            // 阶段 8: `/proc/self/...` is generated from the PCB on every read;
            // everything else comes from the memory/ext4 filesystem.
            let pcb = current_pcb();
            let data = {
                let guard = pcb.lock();
                match crate::procfs::content(&guard, &entry.path) {
                    Some(data) => data,
                    None => entry.file_system.read_all(&entry.path).ok_or(AxError::NotFound)?,
                }
            };
            let off = *entry.offset.lock() as usize;
            if off >= data.len() {
                return Ok(0);
            }
            let n = count.min(data.len() - off);
            let guard = pcb.lock();
            write_user_bytes(&guard, buf_ptr, &data[off..off + n])?;
            *entry.offset.lock() = (off + n) as u64;
            Ok(n as isize)
        }
    }
}

/// sys_pread64: Read without changing the file offset.
fn sys_pread64(fd: usize, buf_ptr: usize, count: usize, offset: i64) -> AxResult<isize> {
    if offset < 0 {
        return Err(AxError::InvalidInput);
    }
    let entry = fd_entry_of(fd)?;
    match entry.kind {
        FdKind::File => {
            // 阶段 8: `/proc/self/...` is generated from the PCB, like `read()`.
            let pcb = current_pcb();
            let data = {
                let guard = pcb.lock();
                match crate::procfs::content(&guard, &entry.path) {
                    Some(data) => data,
                    None => entry.file_system.read_all(&entry.path).ok_or(AxError::NotFound)?,
                }
            };
            let off = offset as usize;
            if off >= data.len() {
                return Ok(0);
            }
            let n = count.min(data.len() - off);
            let guard = pcb.lock();
            write_user_bytes(&guard, buf_ptr, &data[off..off + n])?;
            Ok(n as isize)
        }
        FdKind::Stdin => Err(linux_err(LinuxError::ESPIPE)),
        _ => sys_read(fd, buf_ptr, count),
    }
}

fn read_iovecs(iov_ptr: usize, iovcnt: usize) -> AxResult<Vec<(usize, usize)>> {
    const IOV_MAX: usize = 1024;
    if iovcnt > IOV_MAX {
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

fn udp_iovec_buffer(size: usize) -> AxResult<Vec<u8>> {
    let mut buffer = Vec::new();
    buffer.try_reserve_exact(size).map_err(|_| AxError::NoMemory)?;
    buffer.resize(size, 0);
    Ok(buffer)
}

fn sys_readv(fd: usize, iov_ptr: usize, iovcnt: usize) -> AxResult<isize> {
    let stdin_flags = fd_entry_of(fd)
        .ok()
        .and_then(|entry| matches!(entry.kind, FdKind::Stdin).then_some(entry.flags));
    if let Some(flags) = stdin_flags {
        check_stdin_read_access(flags)?;
    }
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
    if let Ok(socket) = crate::net::Socket::from_fd(fd) {
        if let crate::net::Socket::Udp(udp) = socket.as_ref() {
            let capacity = iovecs.iter()
                .fold(0usize, |sum, &(_, len)| sum.saturating_add(len))
                .min(MAX_IPV4_UDP_PAYLOAD);
            if capacity == 0 {
                return Ok(0);
            }
            let mut buffer = udp_iovec_buffer(capacity)?;
            let (received, _) = crate::net::recv_udp(udp, &mut buffer)?;
            return Ok(scatter_iovecs(&iovecs, &buffer[..received])? as isize);
        }
    }

    let mut total = 0usize;
    for (base, len) in iovecs {
        if len == 0 {
            continue;
        }
        let n = sys_read(fd, base, len)?;
        total += n as usize;
        if (n as usize) < len {
            break;
        }
    }
    Ok(total as isize)
}

/// sys_write: Write to a file descriptor.
fn sys_write(fd: usize, buf_ptr: usize, count: usize) -> AxResult<isize> {
    let entry = match fd_entry_of(fd) {
        Ok(entry) if matches!(entry.kind, FdKind::Epoll(_)) => return Err(AxError::InvalidInput),
        _ if count == 0 => return Ok(0),
        Ok(entry) => entry,
        Err(AxError::BadFileDescriptor) => return crate::net::sys_send(fd, buf_ptr, count, 0),
        Err(error) => return Err(error),
    };
    let pcb = current_pcb();
    let pcb_guard = pcb.lock();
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
        FdKind::PipeWrite(pipe) => {
            if pipe.readers.load(Ordering::Acquire) == 0 {
                return Err(AxError::BrokenPipe);
            }
            pipe.buffer.lock().extend(buf.iter().copied());
            Ok(buf.len() as isize)
        }
        FdKind::SocketPair { tx, .. } => {
            if tx.readers.load(Ordering::Acquire) == 0 {
                return Err(AxError::BrokenPipe);
            }
            tx.buffer.lock().extend(buf.iter().copied());
            Ok(buf.len() as isize)
        }
        FdKind::File => {
            if entry.flags & O_WRONLY as u32 == 0 && entry.flags & O_RDWR as u32 == 0 {
                return Err(AxError::BadFileDescriptor);
            }
            let off = if entry.flags & O_APPEND != 0 {
                entry.file_system.metadata(&entry.path).map(|m| m.size as usize).unwrap_or(0)
            } else {
                *entry.offset.lock() as usize
            };
            entry.file_system.write_at(&entry.path, off, &buf).ok_or(AxError::Io)?;
            *entry.offset.lock() = (off + buf.len()) as u64;
            Ok(buf.len() as isize)
        }
        FdKind::Dir => Err(AxError::IsADirectory),
        FdKind::Null | FdKind::Zero => Ok(buf.len() as isize),
        FdKind::Epoll(_) => Err(AxError::InvalidInput),
        FdKind::Stdin | FdKind::PipeRead(_) => Err(AxError::BadFileDescriptor),
    }
}

fn sys_pwrite64(fd: usize, buf_ptr: usize, count: usize, offset: i64) -> AxResult<isize> {
    if offset < 0 {
        return Err(AxError::InvalidInput);
    }
    let entry = fd_entry_of(fd)?;
    if !matches!(entry.kind, FdKind::File) {
        return Err(AxError::BadFileDescriptor);
    }
    let pcb = current_pcb();
    let guard = pcb.lock();
    let buf = read_user_vec(&guard, buf_ptr, count)?;
    entry.file_system.write_at(&entry.path, offset as usize, &buf).ok_or(AxError::Io)?;
    Ok(buf.len() as isize)
}

fn sys_writev(fd: usize, iov_ptr: usize, iovcnt: usize) -> AxResult<isize> {
    if iovcnt == 0 {
        return Ok(0);
    }
    let iovecs = read_iovecs(iov_ptr, iovcnt)?;
    if let Ok(socket) = crate::net::Socket::from_fd(fd) {
        if let crate::net::Socket::Udp(udp) = socket.as_ref() {
            let size = iovecs.iter()
                .try_fold(0usize, |sum, &(_, len)| sum.checked_add(len))
                .filter(|&size| size <= MAX_IPV4_UDP_PAYLOAD)
                .ok_or_else(|| linux_err(LinuxError::EMSGSIZE))?;
            if size == 0 {
                return Ok(0);
            }
            let mut buffer = udp_iovec_buffer(size)?;
            {
                let pcb = current_pcb();
                let guard = pcb.lock();
                let aspace = guard.aspace.lock();
                let mut start = 0;
                for &(base, len) in &iovecs {
                    if len != 0 {
                        aspace.read(VirtAddr::from_usize(base), &mut buffer[start..start + len])
                            .map_err(|_| AxError::BadAddress)?;
                        start += len;
                    }
                }
            }
            return Ok(crate::net::send_udp(udp, &buffer)? as isize);
        }
    }
    let mut total = 0usize;
    for (base, len) in iovecs {
        if len == 0 {
            continue;
        }
        let n = sys_write(fd, base, len)?;
        total += n as usize;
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
    if path.is_empty() {
        return Err(AxError::NotFound);
    }
    if path.starts_with('/') {
        return Ok(memfs::resolve_from("/", &memfs::FileSystem::default(), path, follow_final));
    }
    let pcb = current_pcb();
    let (base, file_system) = {
        let guard = pcb.lock();
        if dirfd as isize == AT_FDCWD {
            let cwd = guard.cwd.lock().clone();
            (cwd.name, cwd.file_system)
        } else {
            match guard.fd_table.lock().get(dirfd) {
                Some(e) if matches!(e.kind, FdKind::Dir) => (e.path.clone(), e.file_system.clone()),
                Some(_) => return Err(AxError::NotADirectory),
                None => return Err(AxError::BadFileDescriptor),
            }
        }
    };
    Ok(memfs::resolve_from(&base, &file_system, path, follow_final))
}

/// sys_openat: Open a file relative to a directory fd.
fn sys_openat(dirfd: usize, path_ptr: usize, flags: usize, _mode: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let path = {
        let guard = pcb.lock();
        read_user_string(&guard, path_ptr, 4096)?
    };
    let memfs::ResolvedPath { name: path, file_system } = resolve_at(dirfd, &path)?;
    let flags = flags as u32;

    let kind = match path.as_str() {
        "/dev/null" => Some(FdKind::Null),
        "/dev/zero" => Some(FdKind::Zero),
        "/dev/stdin" => Some(FdKind::Stdin),
        "/dev/stdout" => Some(FdKind::Stdout),
        "/dev/stderr" => Some(FdKind::StdErr),
        _ => None,
    };

    let pcb_guard = pcb.lock();
    let mut fd_table = pcb_guard.fd_table.lock();
    if let Some(kind) = kind {
        let fd = fd_table.alloc_entry(flags, path, kind).ok_or(AxError::NoMemory)?;
        return Ok(fd as isize);
    }

    // 阶段 8: synthetic procfs. `/proc/self/...` is not a real file, so it has to
    // be recognized before the memory filesystem is asked about it. The content
    // itself is generated on `read` (see `sys_read`, `crate::procfs::content`).
    if let Some(proc_entry) = crate::procfs::lookup(&pcb_guard, &path) {
        if flags & (O_WRONLY | O_RDWR) != 0 {
            return Err(AxError::PermissionDenied); // read-only pseudo files
        }
        if proc_entry.is_dir {
            let fd = fd_table
                .alloc_entry(flags, path, FdKind::Dir)
                .ok_or(AxError::NoMemory)?;
            return Ok(fd as isize);
        }
        if flags & O_DIRECTORY != 0 {
            return Err(AxError::NotADirectory);
        }
        let fd = fd_table
            .alloc_entry(flags, path, FdKind::File)
            .ok_or(AxError::NoMemory)?;
        return Ok(fd as isize);
    }

    let existed = file_system.exists(&path);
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
        if !file_system.create_file(&path) {
            return Err(AxError::Io);
        }
    } else if flags & O_CREAT != 0 && flags & O_EXCL != 0 {
        return Err(AxError::AlreadyExists);
    }

    let meta = file_system.metadata(&path).ok_or(AxError::NotFound)?;
    if meta.is_dir {
        if flags & (O_WRONLY | O_RDWR) != 0 {
            return Err(AxError::IsADirectory);
        }
        let fd = fd_table
            .alloc_fs_entry(flags, path, FdKind::Dir, file_system)
            .ok_or(AxError::NoMemory)?;
        return Ok(fd as isize);
    }
    if flags & O_DIRECTORY != 0 {
        return Err(AxError::NotADirectory);
    }
    if flags & O_TRUNC != 0 && !file_system.truncate(&path, 0) {
        return Err(AxError::Io);
    }

    let fd = fd_table
        .alloc_fs_entry(flags, path, FdKind::File, file_system)
        .ok_or(AxError::NoMemory)?;
    if let Some(entry) = fd_table.get_mut(fd) {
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

/// sys_dup: Duplicate a file descriptor to the lowest free number.
///
/// 阶段 7：sockets are duplicated too, and -- per POSIX -- the new descriptor
/// does **not** inherit `FD_CLOEXEC`. The target number is picked before the
/// duplication so a failure leaves no half-created descriptor behind.
fn sys_dup(old_fd: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let pcb_guard = pcb.lock();
    let mut fd_table = pcb_guard.fd_table.lock();
    let new_fd = fd_table.free_fd_at_least(0).ok_or(AxError::NoMemory)?;
    fd_table.dup2(old_fd, new_fd, false)?;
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
        .dup2(old_fd, new_fd, flags & O_CLOEXEC as usize != 0)?;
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
/// Byte-range locks (`F_GETLK` / `F_SETLK` / `F_SETLKW`) are not implemented:
/// nothing in this kernel would enforce them, and `flock()` is its own syscall.
fn sys_fcntl(fd: usize, cmd: usize, arg: usize) -> AxResult<isize> {
    const F_DUPFD: usize = 0;
    const F_GETFD: usize = 1;
    const F_SETFD: usize = 2;
    const F_GETFL: usize = 3;
    const F_SETFL: usize = 4;
    const F_DUPFD_CLOEXEC: usize = 1030;
    const FD_CLOEXEC: u32 = 1;

    let pcb = current_pcb();
    let pcb_guard = pcb.lock();
    let mut fd_table = pcb_guard.fd_table.lock();
    match cmd {
        F_DUPFD | F_DUPFD_CLOEXEC => {
            // Linux reports `EINVAL` (not `ENOMEM`) when `arg` is beyond the open
            // file limit.
            if arg >= process::MAX_FD {
                return Err(AxError::InvalidInput);
            }
            let new_fd = fd_table.free_fd_at_least(arg).ok_or(AxError::NoMemory)?;
            fd_table.dup2(fd, new_fd, cmd == F_DUPFD_CLOEXEC)?;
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
            fd_table.set_status_flags(fd, arg as u32)?;
            Ok(0)
        }
        _ => Err(AxError::Unsupported),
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
        None => entry.file_system.metadata(path).map(|m| m.size as i64).unwrap_or(0),
    }
}

/// sys_lseek: Seek to a position in a file.
fn sys_lseek(fd: usize, offset: i64, whence: usize) -> AxResult<isize> {
    let entry = fd_entry_of(fd)?;
    if matches!(entry.kind, FdKind::Epoll(_)) {
        return Err(linux_err(LinuxError::ESPIPE));
    }
    let size = file_size(&entry);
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

/// sys_ioctl: Terminal window size and non-blocking mode are meaningful even
/// without a real tty; other requests are rejected instead of pretending.
fn sys_ioctl(fd: usize, request: usize, arg: usize) -> AxResult<isize> {
    const TIOCGWINSZ: usize = 0x5413;
    const FIONBIO: usize = 0x5421;
    if request == FIONBIO {
        let pcb = current_pcb();
        let guard = pcb.lock();
        let mut flags = [0; core::mem::size_of::<i32>()];
        let copied = guard.aspace.lock().read(VirtAddr::from_usize(arg), &mut flags)
            .map_err(|_| AxError::BadAddress);
        // Keep validation and the update under one FD-table lock, without
        // nesting it inside the address-space lock.
        let mut fd_table = guard.fd_table.lock();
        fd_table.fd_flags(fd)?;
        copied?;
        fd_table.set_nonblocking(fd, i32::from_ne_bytes(flags) != 0)?;
        return Ok(0);
    }

    fd_entry_of(fd)?;
    match request {
        TIOCGWINSZ => {
            let pcb = current_pcb();
            let guard = pcb.lock();
            let mut ws = [0u8; 8];
            ws[0..2].copy_from_slice(&24u16.to_le_bytes()); // rows
            ws[2..4].copy_from_slice(&80u16.to_le_bytes()); // cols
            write_user_bytes(&guard, arg, &ws)?;
            Ok(0)
        }
        0x5401 => Ok(0), // TCGETS: accept default termios
        _ => Err(AxError::Unsupported),
    }
}

const S_IFREG: u32 = 0o100000;
const S_IFDIR: u32 = 0o040000;
const S_IFCHR: u32 = 0o020000;
const S_IFIFO: u32 = 0o010000;
const S_IFSOCK: u32 = 0o140000;

#[derive(Clone, Copy)]
struct StatInfo {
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
    let now = axhal::time::wall_time().as_secs() as i64;
    buf[8..16].copy_from_slice(&info.ino.to_le_bytes());
    buf[16..20].copy_from_slice(&info.mode.to_le_bytes());
    buf[20..24].copy_from_slice(&info.nlink.to_le_bytes());
    buf[24..28].copy_from_slice(&info.uid.to_le_bytes());
    buf[28..32].copy_from_slice(&info.gid.to_le_bytes());
    buf[32..40].copy_from_slice(&info.rdev.to_le_bytes());
    buf[48..56].copy_from_slice(&(info.size as i64).to_le_bytes());
    buf[56..60].copy_from_slice(&4096i32.to_le_bytes());
    buf[64..72].copy_from_slice(&(info.blocks as i64).to_le_bytes());
    for off in [72usize, 88, 104] {
        buf[off..off + 8].copy_from_slice(&now.to_le_bytes());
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
    // 阶段 8: a `/proc` pseudo file exists even though no filesystem has it.
    if let Some(entry) = crate::procfs::lookup(guard, path) {
        return Ok(StatInfo {
            ino: file_system.ino(path),
            mode: if entry.is_dir {
                S_IFDIR | 0o555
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
    let m = file_system.metadata(path).ok_or(AxError::NotFound)?;
    Ok(StatInfo {
        ino: m.ino,
        mode: m.mode,
        nlink: if m.is_dir { 2 } else { 1 },
        uid: m.uid,
        gid: m.gid,
        size: m.size,
        blocks: m.blocks,
        rdev: 0,
    })
}

fn stat_for_fd(
    guard: &axstd::sync::MutexGuard<'_, ProcessControlBlock>,
    fd: usize,
    entry: &process::FdEntry,
) -> AxResult<StatInfo> {
    match &entry.kind {
        FdKind::File | FdKind::Dir => stat_for_path(guard, &entry.path, &entry.file_system),
        FdKind::Stdout | FdKind::StdErr | FdKind::Null | FdKind::Zero => Ok(StatInfo {
            ino: 0x100 + fd as u64,
            mode: S_IFCHR | 0o666,
            nlink: 1,
            uid: 0,
            gid: 0,
            size: 0,
            blocks: 0,
            rdev: 0,
        }),
        FdKind::SocketPair { .. } => Ok(StatInfo {
            ino: 0x400 + fd as u64,
            mode: S_IFSOCK | 0o600,
            nlink: 1,
            uid: 0,
            gid: 0,
            size: 0,
            blocks: 0,
            rdev: 0,
        }),
        FdKind::PipeRead(_) | FdKind::PipeWrite(_) => Ok(StatInfo {
            ino: 0x200 + fd as u64,
            mode: S_IFIFO | 0o600,
            nlink: 1,
            uid: 0,
            gid: 0,
            size: 0,
            blocks: 0,
            rdev: 0,
        }),
        FdKind::Epoll(_) => Ok(StatInfo {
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
            ino: 0x100 + fd as u64,
            mode: S_IFCHR | 0o666,
            nlink: 1,
            uid: 0,
            gid: 0,
            size: 0,
            blocks: 0,
            rdev: 0,
        }),
    }
}

/// sys_fstat: Get file status.
fn sys_fstat(fd: usize, stat_ptr: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let guard = pcb.lock();
    let entry = guard.fd_table.lock().get(fd).cloned();
    let info = match entry {
        Some(e) => stat_for_fd(&guard, fd, &e)?,
        None => {
            if guard.fd_table.lock().get_socket(fd).is_some() {
                StatInfo {
                    ino: 0x300 + fd as u64,
                    mode: S_IFSOCK | 0o600,
                    nlink: 1,
                    uid: 0,
                    gid: 0,
                    size: 0,
                    blocks: 0,
                    rdev: 0,
                }
            } else {
                return Err(AxError::BadFileDescriptor);
            }
        }
    };
    write_user_bytes(&guard, stat_ptr, &encode_stat(info))?;
    Ok(0)
}

fn sys_newfstatat(
    dirfd: usize,
    path_ptr: usize,
    stat_ptr: usize,
    flags: usize,
) -> AxResult<isize> {
    const AT_EMPTY_PATH: usize = 0x1000;
    let pcb = current_pcb();
    let path = {
        let guard = pcb.lock();
        read_user_string(&guard, path_ptr, 4096)?
    };

    let info = if path.is_empty() && flags & AT_EMPTY_PATH != 0 {
        let guard = pcb.lock();
        match guard.fd_table.lock().get(dirfd).cloned() {
            Some(e) => stat_for_fd(&guard, dirfd, &e)?,
            None => return Err(AxError::BadFileDescriptor),
        }
    } else {
        let path = resolve_at(dirfd, &path)?;
        let guard = pcb.lock();
        stat_for_path(&guard, &path, &path.file_system)?
    };

    let guard = pcb.lock();
    write_user_bytes(&guard, stat_ptr, &encode_stat(info))?;
    Ok(0)
}

fn sys_statx(
    dirfd: usize,
    path_ptr: usize,
    flags: usize,
    mask: usize,
    buf_ptr: usize,
) -> AxResult<isize> {
    let _ = (flags, mask);
    let pcb = current_pcb();
    let path = {
        let guard = pcb.lock();
        read_user_string(&guard, path_ptr, 4096)?
    };
    let path = resolve_at(dirfd, &path)?;
    let info = {
        let guard = pcb.lock();
        stat_for_path(&guard, &path, &path.file_system)?
    };
    let now = axhal::time::wall_time().as_secs() as i64;

    let mut buf = [0u8; 256];
    buf[0..4].copy_from_slice(&0x7ffu32.to_le_bytes()); // STATX_BASIC_STATS
    buf[4..8].copy_from_slice(&4096u32.to_le_bytes());
    buf[16..20].copy_from_slice(&info.nlink.to_le_bytes());
    buf[28..30].copy_from_slice(&(info.mode as u16).to_le_bytes());
    buf[32..40].copy_from_slice(&info.ino.to_le_bytes());
    buf[40..48].copy_from_slice(&info.size.to_le_bytes());
    buf[48..56].copy_from_slice(&info.blocks.to_le_bytes());
    for off in [64usize, 80, 96, 112] {
        buf[off..off + 8].copy_from_slice(&now.to_le_bytes());
    }

    let guard = pcb.lock();
    write_user_bytes(&guard, buf_ptr, &buf)?;
    Ok(0)
}

fn sys_faccessat(dirfd: usize, path_ptr: usize, mode: usize) -> AxResult<isize> {
    let _ = mode;
    let pcb = current_pcb();
    let path = {
        let guard = pcb.lock();
        read_user_string(&guard, path_ptr, 4096)?
    };
    let path = resolve_at(dirfd, &path)?;
    if path.file_system.exists(&path) {
        Ok(0)
    } else {
        Err(AxError::NotFound)
    }
}

/// sys_getdents64: Fill the user buffer with Linux `linux_dirent64` records.
fn sys_getdents64(fd: usize, dirp: usize, count: usize) -> AxResult<isize> {
    let entry = fd_entry_of(fd)?;
    if !matches!(entry.kind, FdKind::Dir) {
        return Err(AxError::NotADirectory);
    }
    // 阶段 8: synthetic `/proc` directories are listed from the PCB.
    let proc_names = {
        let pcb = current_pcb();
        let guard = pcb.lock();
        crate::procfs::entries(&guard, &entry.path)
    };
    let names = match proc_names {
        Some(names) => names,
        None => entry.file_system.list_dir(&entry.path).ok_or(AxError::NotADirectory)?,
    };
    let start = *entry.offset.lock() as usize;

    let mut entries: Vec<(String, u8)> = Vec::with_capacity(names.len() + 2);
    entries.push((String::from("."), 4));
    entries.push((String::from(".."), 4));
    for (name, is_dir) in names {
        entries.push((name, if is_dir { 4 } else { 8 }));
    }
    if start >= entries.len() {
        return Ok(0);
    }

    let mut out = Vec::new();
    let mut idx = start;
    while idx < entries.len() {
        let (name, ty) = &entries[idx];
        let name_len = name.len();
        let reclen = (19 + name_len + 1 + 7) & !7;
        if out.len() + reclen > count {
            if out.is_empty() {
                return Err(AxError::InvalidInput);
            }
            break;
        }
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
        let ino = if name == ".." {
            memfs::filesystem(&full).ino(&full)
        } else {
            entry.file_system.ino(&full)
        };

        let base = out.len();
        out.resize(base + reclen, 0);
        out[base..base + 8].copy_from_slice(&ino.to_le_bytes());
        out[base + 8..base + 16].copy_from_slice(&((idx + 1) as i64).to_le_bytes());
        out[base + 16..base + 18].copy_from_slice(&(reclen as u16).to_le_bytes());
        out[base + 18] = *ty;
        out[base + 19..base + 19 + name_len].copy_from_slice(name.as_bytes());
        idx += 1;
    }
    *entry.offset.lock() = idx as u64;

    let pcb = current_pcb();
    let guard = pcb.lock();
    write_user_bytes(&guard, dirp, &out)?;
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
    if !path.file_system.is_dir(&path) {
        return Err(AxError::NotADirectory);
    }
    let guard = pcb.lock();
    *guard.cwd.lock() = path;
    Ok(0)
}

/// sys_getcwd: Get current working directory.
fn sys_getcwd(buf_ptr: usize, size: usize) -> AxResult<isize> {
    if size == 0 {
        return Err(AxError::InvalidInput);
    }
    let pcb = current_pcb();
    let guard = pcb.lock();
    let cwd = guard.cwd.lock().clone();
    let bytes = cwd.as_bytes();
    if bytes.len() + 1 > size {
        return Err(AxError::InvalidInput);
    }
    write_user_bytes(&guard, buf_ptr, bytes)?;
    write_user_bytes(&guard, buf_ptr + bytes.len(), &[0])?;
    Ok(buf_ptr as isize)
}

/// sys_pipe2: Create a real shared-buffer pipe.
fn sys_pipe2(pipefd_ptr: usize, flags: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let guard = pcb.lock();
    let mut fd_table = guard.fd_table.lock();
    let (r, w) = fd_table.create_pipe().ok_or(AxError::NoMemory)?;
    for fd in [r, w] {
        if let Some(e) = fd_table.get_mut(fd) {
            e.flags |= (flags as u32) & (O_CLOEXEC | crate::process::O_NONBLOCK);
        }
    }
    let pipefds = [r as u32, w as u32];
    let mut bytes = [0u8; 8];
    bytes[0..4].copy_from_slice(&pipefds[0].to_le_bytes());
    bytes[4..8].copy_from_slice(&pipefds[1].to_le_bytes());
    write_user_bytes(&guard, pipefd_ptr, &bytes)?;
    Ok(0)
}

fn sys_mkdirat(dirfd: usize, path_ptr: usize, _mode: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let path = {
        let guard = pcb.lock();
        read_user_string(&guard, path_ptr, 4096)?
    };
    let path = resolve_at(dirfd, &path)?;
    if path.file_system.exists(&path) {
        return Err(AxError::AlreadyExists);
    }
    if path.file_system.create_dir(&path) {
        Ok(0)
    } else {
        Err(AxError::NotFound)
    }
}

fn sys_unlinkat(dirfd: usize, path_ptr: usize, flags: usize) -> AxResult<isize> {
    const AT_REMOVEDIR: usize = 0x200;
    let pcb = current_pcb();
    let path = {
        let guard = pcb.lock();
        read_user_string(&guard, path_ptr, 4096)?
    };
    let path = resolve_at_nofollow(dirfd, &path)?;
    let is_dir = path.file_system.is_dir(&path);
    if flags & AT_REMOVEDIR != 0 {
        if memfs::mount_covers_path(&path) {
            return Err(linux_err(LinuxError::EBUSY));
        }
        if !is_dir {
            return Err(AxError::NotADirectory);
        }
        if path.file_system.remove_dir(&path) { Ok(0) } else { Err(AxError::DirectoryNotEmpty) }
    } else {
        if is_dir {
            return Err(AxError::IsADirectory);
        }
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
    if !old.file_system.exists(&old) {
        return Err(AxError::NotFound);
    }
    if new.file_system.exists(&new) {
        return Err(AxError::AlreadyExists);
    }
    if !old.file_system.same_as(&new.file_system) {
        return Err(linux_err(LinuxError::EXDEV));
    }
    if old.file_system.link(&old, &new) { Ok(0) } else { Err(AxError::Io) }
}

fn sys_renameat(
    olddirfd: usize,
    oldpath_ptr: usize,
    newdirfd: usize,
    newpath_ptr: usize,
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
    if !old.file_system.exists(&old) {
        return Err(AxError::NotFound);
    }
    if !old.file_system.same_as(&new.file_system) {
        return Err(linux_err(LinuxError::EXDEV));
    }
    if memfs::mount_covers_path(&old) || memfs::mount_covers_path(&new) {
        return Err(linux_err(LinuxError::EBUSY));
    }
    if old.file_system.rename(&old, &new) { Ok(0) } else { Err(AxError::Io) }
}

/// Mount a new RAM filesystem over an existing directory.
fn sys_mount(
    source_ptr: usize,
    target_ptr: usize,
    fstype_ptr: usize,
    flags: usize,
    data_ptr: usize,
) -> AxResult<isize> {
    if flags != 0 {
        return Err(AxError::InvalidInput);
    }
    let (target, fstype) = {
        let pcb = current_pcb();
        let guard = pcb.lock();
        if source_ptr != 0 {
            read_user_string(&guard, source_ptr, 4096)?;
        }
        if data_ptr != 0 && !read_user_string(&guard, data_ptr, 4096)?.is_empty() {
            return Err(AxError::InvalidInput);
        }
        (
            read_user_string(&guard, target_ptr, 4096)?,
            read_user_string(&guard, fstype_ptr, 32)?,
        )
    };
    if !matches!(fstype.as_str(), "tmpfs" | "ramfs") {
        return Err(linux_err(LinuxError::ENODEV));
    }
    let target = resolve_at(AT_FDCWD as usize, &target)?;
    memfs::mount_memory(&target)?;
    Ok(0)
}

/// Unmount a RAM filesystem and uncover the original directory.
fn sys_umount2(target_ptr: usize, flags: usize) -> AxResult<isize> {
    if flags != 0 {
        return Err(AxError::InvalidInput);
    }
    let target = {
        let pcb = current_pcb();
        let guard = pcb.lock();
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
    if linkpath.file_system.create_symlink(&target, &linkpath) {
        Ok(0)
    } else if linkpath.file_system.exists(&linkpath) {
        Err(AxError::AlreadyExists)
    } else {
        Err(AxError::NotFound)
    }
}

/// sys_readlinkat: Read value of a symbolic link.
fn sys_readlinkat(dirfd: usize, path_ptr: usize, buf_ptr: usize, bufsiz: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let path = {
        let guard = pcb.lock();
        read_user_string(&guard, path_ptr, 4096)?
    };
    let path = resolve_at_nofollow(dirfd, &path)?;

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

/// sys_fchmodat: Change file permissions (relative to directory).
fn sys_fchmodat(dirfd: usize, path_ptr: usize, mode: usize, _flags: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let path = {
        let guard = pcb.lock();
        read_user_string(&guard, path_ptr, 4096)?
    };
    let path = resolve_at(dirfd, &path)?;
    if !path.file_system.exists(&path) {
        return Err(AxError::NotFound);
    }
    path.file_system.set_mode(&path, mode as u32);
    Ok(0)
}

/// sys_fchmod: Change file permissions by fd.
fn sys_fchmod(fd: usize, mode: usize) -> AxResult<isize> {
    let entry = fd_entry_of(fd)?;
    if !matches!(entry.kind, FdKind::File | FdKind::Dir) {
        return Err(AxError::InvalidInput);
    }
    entry.file_system.set_mode(&entry.path, mode as u32);
    Ok(0)
}

/// sys_fchownat: Change file ownership (relative to directory).
fn sys_fchownat(dirfd: usize, path_ptr: usize, owner: usize, group: usize, _flags: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let path = {
        let guard = pcb.lock();
        read_user_string(&guard, path_ptr, 4096)?
    };
    let path = resolve_at(dirfd, &path)?;
    let meta = path.file_system.metadata(&path).ok_or(AxError::NotFound)?;
    let uid = if owner == usize::MAX { meta.uid } else { owner as u32 };
    let gid = if group == usize::MAX { meta.gid } else { group as u32 };
    path.file_system.set_owner(&path, uid, gid);
    Ok(0)
}

/// sys_fchown: Change file ownership by fd.
fn sys_fchown(fd: usize, owner: usize, group: usize) -> AxResult<isize> {
    let entry = fd_entry_of(fd)?;
    let meta = entry.file_system.metadata(&entry.path).ok_or(AxError::NotFound)?;
    let uid = if owner == usize::MAX { meta.uid } else { owner as u32 };
    let gid = if group == usize::MAX { meta.gid } else { group as u32 };
    entry.file_system.set_owner(&entry.path, uid, gid);
    Ok(0)
}

/// sys_truncate: Truncate a file to a specified length.
fn sys_truncate(path_ptr: usize, length: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let path = {
        let guard = pcb.lock();
        read_user_string(&guard, path_ptr, 4096)?
    };
    let path = resolve_at(AT_FDCWD as usize, &path)?;
    let meta = path.file_system.metadata(&path).ok_or(AxError::NotFound)?;
    if meta.is_dir {
        return Err(AxError::IsADirectory);
    }
    if !path.file_system.truncate(&path, length) {
        return Err(AxError::Io);
    }
    Ok(0)
}

/// sys_ftruncate: Truncate a file to a specified length by fd.
fn sys_ftruncate(fd: usize, length: usize) -> AxResult<isize> {
    let entry = fd_entry_of(fd)?;
    if matches!(entry.kind, FdKind::Dir) {
        return Err(AxError::IsADirectory);
    }
    if !matches!(entry.kind, FdKind::File) {
        return Err(AxError::InvalidInput);
    }
    if !entry.file_system.truncate(&entry.path, length) {
        return Err(AxError::Io);
    }
    Ok(0)
}

/// sys_fsync: Synchronize a file's in-core state with storage.
fn sys_fsync(fd: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let pcb_guard = pcb.lock();
    let fd_table = pcb_guard.fd_table.lock();
    if fd_table.get(fd).is_some() {
        // In-memory filesystem: sync is a no-op
        Ok(0)
    } else {
        Err(AxError::BadFileDescriptor)
    }
}

/// sys_fdatasync: Synchronize a file's data with storage.
fn sys_fdatasync(fd: usize) -> AxResult<isize> {
    // Same as fsync for our purposes
    sys_fsync(fd)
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

/// sys_gettimeofday: Get the current time of day.
fn sys_gettimeofday(tv_ptr: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let pcb_guard = pcb.lock();
    let time = axhal::time::wall_time();
    let secs = time.as_secs() as u64;
    let usecs = time.subsec_micros() as u64;
    // struct timeval { tv_sec: i64, tv_usec: i64 }
    let mut buf = [0u8; 16];
    buf[0..8].copy_from_slice(&secs.to_le_bytes());
    buf[8..16].copy_from_slice(&usecs.to_le_bytes());
    pcb_guard.aspace.lock().write(VirtAddr::from_usize(tv_ptr), &buf)?;
    Ok(0)
}

fn clock_now(clockid: usize) -> axhal::time::TimeValue {
    const CLOCK_REALTIME: usize = 0;
    const CLOCK_REALTIME_COARSE: usize = 5;
    const CLOCK_TAI: usize = 11;
    match clockid {
        CLOCK_REALTIME | CLOCK_REALTIME_COARSE | CLOCK_TAI => axhal::time::wall_time(),
        _ => axhal::time::monotonic_time(),
    }
}

/// sys_clock_gettime: Get clock time.
fn sys_clock_gettime(clockid: usize, tp_ptr: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let guard = pcb.lock();
    let time = clock_now(clockid);
    let mut buf = [0u8; 16];
    buf[0..8].copy_from_slice(&(time.as_secs() as i64).to_le_bytes());
    buf[8..16].copy_from_slice(&(time.subsec_nanos() as i64).to_le_bytes());
    write_user_bytes(&guard, tp_ptr, &buf)?;
    Ok(0)
}

fn sys_clock_getres(clockid: usize, tp_ptr: usize) -> AxResult<isize> {
    let _ = clockid;
    if tp_ptr == 0 {
        return Ok(0);
    }
    let pcb = current_pcb();
    let guard = pcb.lock();
    let mut buf = [0u8; 16];
    buf[8..16].copy_from_slice(&1_000i64.to_le_bytes()); // 1 microsecond
    write_user_bytes(&guard, tp_ptr, &buf)?;
    Ok(0)
}

fn read_timespec(ptr: usize) -> AxResult<core::time::Duration> {
    let pcb = current_pcb();
    let guard = pcb.lock();
    let raw = read_user_vec(&guard, ptr, 16)?;
    let secs = i64::from_le_bytes(raw[0..8].try_into().unwrap());
    let nsecs = i64::from_le_bytes(raw[8..16].try_into().unwrap());
    if secs < 0 || !(0..1_000_000_000).contains(&nsecs) {
        return Err(AxError::InvalidInput);
    }
    Ok(core::time::Duration::new(secs as u64, nsecs as u32))
}

fn sys_clock_nanosleep(
    clockid: usize,
    flags: usize,
    req_ptr: usize,
    _rem_ptr: usize,
) -> AxResult<isize> {
    const TIMER_ABSTIME: usize = 1;
    let dur = read_timespec(req_ptr)?;
    if flags & TIMER_ABSTIME != 0 {
        let now = clock_now(clockid);
        let now_ns = now.as_nanos();
        let want_ns = dur.as_nanos();
        if want_ns > now_ns {
            axtask::sleep(core::time::Duration::from_nanos((want_ns - now_ns) as u64));
        }
    } else {
        axtask::sleep(dur);
    }
    Ok(0)
}

/// sys_nanosleep: Sleep for a specified time.
///
/// The duration is copied out of user space first (holding the PCB/aspace lock
/// only while reading). The lock MUST be released before blocking: sleeping
/// with the PCB lock held would deadlock every other task that touches this
/// process (signal delivery, child exit, the parent's `wait`).
fn sys_nanosleep(req_ptr: usize, _rem_ptr: usize) -> AxResult<isize> {
    let duration = read_timespec(req_ptr)?;
    if !duration.is_zero() {
        axtask::sleep(duration);
    }
    Ok(0)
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
    // nodename
    let nodename = b"oscomp\0";
    buf[65..65 + nodename.len()].copy_from_slice(nodename);
    // release
    let release = b"5.0.0\0";
    buf[130..130 + release.len()].copy_from_slice(release);
    // version
    let version = b"ArceOS oscomp-runner\0";
    buf[195..195 + version.len()].copy_from_slice(version);
    // machine
    #[cfg(target_arch = "riscv64")]
    let machine = b"riscv64\0";
    #[cfg(target_arch = "loongarch64")]
    let machine = b"loongarch64\0";
    #[cfg(not(any(target_arch = "riscv64", target_arch = "loongarch64")))]
    let machine = b"unknown\0";
    buf[260..260 + machine.len()].copy_from_slice(machine);
    pcb_guard.aspace.lock().write(VirtAddr::from_usize(buf_ptr), &buf)?;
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
    const PR_SET_DUMPABLE: usize = 4;
    const PR_SET_NAME: usize = 15;
    const PR_GET_NAME: usize = 16;
    match option {
        PR_SET_DUMPABLE => Ok(0),
        PR_SET_NAME | PR_GET_NAME => {
            let pcb = current_pcb();
            let guard = pcb.lock();
            let mut name = [0u8; 16];
            if option == PR_SET_NAME {
                let s = read_user_string(&guard, arg2, 16)?;
                let b = s.as_bytes();
                name[..b.len().min(15)].copy_from_slice(&b[..b.len().min(15)]);
            } else {
                let s = guard.argv.lock().first().cloned().unwrap_or_default();
                let b = s.as_bytes();
                name[..b.len().min(15)].copy_from_slice(&b[..b.len().min(15)]);
            }
            write_user_bytes(&guard, arg2, &name)?;
            Ok(0)
        }
        _ => Err(AxError::Unsupported),
    }
}

/// sys_prlimit64: Report the limits the runner actually enforces.
fn sys_prlimit64(_pid: usize, resource: usize, new_limit: usize, old_limit: usize) -> AxResult<isize> {
    const RLIMIT_STACK: usize = 3;
    const RLIMIT_NOFILE: usize = 7;
    let (cur, max) = match resource {
        RLIMIT_STACK => (layout::USER_STACK_SIZE as u64, layout::USER_STACK_SIZE as u64),
        RLIMIT_NOFILE => (process::MAX_FD as u64, process::MAX_FD as u64),
        _ => (u64::MAX, u64::MAX),
    };
    if new_limit != 0 {
        let pcb = current_pcb();
        let guard = pcb.lock();
        let raw = read_user_vec(&guard, new_limit, 16)?;
        let want_cur = u64::from_le_bytes(raw[0..8].try_into().unwrap());
        if want_cur > cur && resource == RLIMIT_NOFILE {
            return Err(AxError::InvalidInput);
        }
    }
    if old_limit != 0 {
        let pcb = current_pcb();
        let guard = pcb.lock();
        let mut raw = [0u8; 16];
        raw[0..8].copy_from_slice(&cur.to_le_bytes());
        raw[8..16].copy_from_slice(&max.to_le_bytes());
        write_user_bytes(&guard, old_limit, &raw)?;
    }
    Ok(0)
}

fn sys_times(buf_ptr: usize) -> AxResult<isize> {
    const TICK_HZ: u64 = 100;
    let elapsed = axhal::time::monotonic_time().as_secs();
    if buf_ptr != 0 {
        let pcb = current_pcb();
        let guard = pcb.lock();
        let tms = [0u8; 32];
        write_user_bytes(&guard, buf_ptr, &tms)?;
    }
    Ok((elapsed * TICK_HZ) as isize)
}

fn sys_getrusage(_who: usize, buf_ptr: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let guard = pcb.lock();
    let mut buf = [0u8; 144];
    let used = axalloc::global_allocator().used_bytes() as i64 / 1024;
    buf[32..40].copy_from_slice(&used.to_le_bytes()); // ru_maxrss
    write_user_bytes(&guard, buf_ptr, &buf)?;
    Ok(0)
}
fn sys_sysinfo(buf_ptr: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let guard = pcb.lock();
    let ga = axalloc::global_allocator();
    let free = ga.available_bytes() as u64;
    let used = ga.used_bytes() as u64;
    let mut buf = [0u8; 112];
    let uptime = axhal::time::monotonic_time().as_secs() as i64;
    buf[0..8].copy_from_slice(&uptime.to_le_bytes());
    buf[32..40].copy_from_slice(&(free + used).to_le_bytes()); // totalram
    buf[40..48].copy_from_slice(&free.to_le_bytes()); // freeram
    let procs = process::process_manager().lock().count() as u16;
    buf[80..82].copy_from_slice(&procs.to_le_bytes());
    buf[104..108].copy_from_slice(&1u32.to_le_bytes()); // mem_unit
    write_user_bytes(&guard, buf_ptr, &buf)?;
    Ok(0)
}

fn sys_get_robust_list(_pid: usize, head_ptr: usize, len_ptr: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let guard = pcb.lock();
    write_user_bytes(&guard, head_ptr, &0u64.to_le_bytes())?;
    write_user_bytes(&guard, len_ptr, &24u64.to_le_bytes())?;
    Ok(0)
}

/// Futex wait queues, one per `(address space, futex word address)`.
///
/// 阶段 6：the key is the *identity* of the address space `Arc` (i.e. per `mm`,
/// like Linux) plus the word address. Threads sharing a memory map -- and
/// `CLONE_VM` children that are not threads -- therefore meet on the same queue,
/// while two processes that happen to map the same virtual address do not wake
/// each other by accident.
///
/// Entries are never reclaimed: a queue is a few words, a run is short, and a
/// recycled `Arc` address can only cause a spurious wakeup (which every waiter
/// re-checks), never a lost one.
static FUTEX_QUEUES: LazyInit<Mutex<BTreeMap<(usize, usize), Arc<axtask::WaitQueue>>>> =
    LazyInit::new();

fn futex_queue(aspace: &Arc<Mutex<AddrSpace>>, addr: usize) -> Arc<axtask::WaitQueue> {
    if !FUTEX_QUEUES.is_inited() {
        FUTEX_QUEUES.init_once(Mutex::new(BTreeMap::new()));
    }
    // `Arc::as_ptr` identifies the memory map: every clone of the same `aspace`
    // (one per thread, one per `CLONE_VM` child) yields the very same pointer.
    let key = (Arc::as_ptr(aspace) as usize, addr);
    let mut map = FUTEX_QUEUES.lock();
    map.entry(key)
        .or_insert_with(|| Arc::new(axtask::WaitQueue::new()))
        .clone()
}

/// Read the 32-bit futex word that sits at `addr` in `aspace`.
fn read_futex_word(aspace: &Arc<Mutex<AddrSpace>>, addr: usize) -> AxResult<u32> {
    let mut raw = [0u8; 4];
    aspace
        .lock()
        .read(VirtAddr::from_usize(addr), &mut raw)?;
    Ok(u32::from_le_bytes(raw))
}

/// Wake up to `count` tasks waiting on the futex word at `addr` and report how
/// many were actually woken (`usize::MAX` = all of them).
///
/// 阶段 6：this is the waker half of the `clear_child_tid` handshake, so the
/// thread exit hook ([`crate::task::clear_child_tid`]) calls it as well as
/// `FUTEX_WAKE` itself. It never blocks and holds no lock on return.
pub(crate) fn futex_wake(aspace: &Arc<Mutex<AddrSpace>>, addr: usize, count: usize) -> usize {
    let q = futex_queue(aspace, addr);
    let mut woken = 0;
    while woken < count {
        if !q.notify_one(true) {
            break;
        }
        woken += 1;
    }
    woken
}

/// sys_futex: the wait/wake pair the pthread runtime needs.
///
/// Supported commands (`FUTEX_PRIVATE_FLAG` is ignored -- our queues are already
/// per address space):
/// * `FUTEX_WAIT` / `FUTEX_WAIT_BITSET` -- sleep while `*uaddr == val`, and
///   return `EAGAIN` (`WouldBlock`) right away if the word already differs, like
///   Linux. The word is read once before queueing and then re-read *inside* the
///   wait condition, so a waker that stores the new value and wakes between
///   those two steps cannot lose the wakeup.
/// * `FUTEX_WAKE` / `FUTEX_WAKE_BITSET` -- wake up to `val` waiters (`0` is
///   treated as `1`, which is forgiving towards callers that pass it by
///   mistake).
///
/// `FUTEX_REQUEUE` / `FUTEX_CMP_REQUEUE` are still unsupported: glibc's
/// `pthread_cond_broadcast` probes them, gets `ENOSYS` and falls back to
/// `FUTEX_WAKE`, which is what keeps condition variables working here.
///
/// Two deliberate simplifications: the `timeout` argument and the bitset
/// (`val3`) of `FUTEX_WAIT_BITSET`/`FUTEX_WAKE_BITSET` are ignored, so a timed
/// wait behaves like an untimed one and still relies on a waker; and a task
/// blocked here is only torn down by `exit_group()` once the wait returns (the
/// 阶段 5 limitation that a thread stuck in a blocking syscall exits at its next
/// trap return).
fn sys_futex(uaddr: usize, op: usize, val: usize) -> AxResult<isize> {
    const FUTEX_WAIT: usize = 0;
    const FUTEX_WAKE: usize = 1;
    const FUTEX_WAIT_BITSET: usize = 9;
    const FUTEX_WAKE_BITSET: usize = 10;
    let cmd = op & 0x7f;

    // The futex word lives in the (shared) address space, not in the PCB: clone
    // the `Arc` out of the PCB lock so that no lock is held while sleeping.
    let aspace = current_pcb().lock().aspace.clone();

    match cmd {
        FUTEX_WAIT | FUTEX_WAIT_BITSET => {
            let expected = val as u32;
            if read_futex_word(&aspace, uaddr)? != expected {
                return Err(AxError::WouldBlock);
            }
            futex_queue(&aspace, uaddr).wait_until(|| {
                // A bad address must not turn into an endless sleep: report
                // "ready" so the caller sees the change it is waiting for.
                read_futex_word(&aspace, uaddr).map_or(true, |word| word != expected)
            });
            Ok(0)
        }
        FUTEX_WAKE | FUTEX_WAKE_BITSET => {
            let n = if val == 0 { 1 } else { val };
            Ok(futex_wake(&aspace, uaddr, n) as isize)
        }
        _ => Err(AxError::Unsupported),
    }
}



fn sys_getaffinity(_pid: usize, cpusetsize: usize, mask_ptr: usize) -> AxResult<isize> {
    let cpus = axhal::cpu_num();
    let bytes = cpus.div_ceil(8);
    // Linux accepts a buffer that is *larger* than the kernel's cpumask and
    // zero-fills the rest; only a too-small buffer is EINVAL. glibc relies on
    // this (`sched_getaffinity()` passes a 4096-byte cpu_set_t), and its
    // `get_nprocs()` fallback fails without it.
    if cpusetsize < bytes || cpusetsize > 0x10000 {
        return Err(AxError::InvalidInput);
    }
    let pcb = current_pcb();
    let guard = pcb.lock();
    let mut mask = alloc::vec![0u8; cpusetsize];
    for cpu in 0..cpus {
        mask[cpu / 8] |= 1 << (cpu % 8);
    }
    write_user_bytes(&guard, mask_ptr, &mask)?;
    Ok(bytes as isize)
}

// ============================================================
// Scheduling policy / parameter syscalls
// ============================================================

/// Policy and priority recorded for the (single) runnable thread group.
///
/// The runner's scheduler does not weight tasks differently, so the only thing
/// that matters for user space is that it can *read back* what it asked for:
/// `rt-tests` (`cyclictest`, `hackbench`, ...) aborts with "unable to get
/// scheduler parameters" when `sched_getparam()` fails, and glibc's
/// `pthread_setschedparam()` reports an error when `sched_setscheduler()` does.
static SCHED_POLICY: AtomicUsize = AtomicUsize::new(SCHED_OTHER);
static SCHED_PRIORITY: AtomicUsize = AtomicUsize::new(0);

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
        return Ok(0);
    }
    let pcb = current_pcb();
    let guard = pcb.lock();
    let buf = read_user_vec(&guard, param_ptr, 4)?;
    let priority = i32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
    Ok(priority.max(0) as usize)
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

/// Validates and records `policy`/`priority`.
///
/// `pid` is accepted as 0 (current thread), the calling thread's tid or the
/// process' tgid: the runner never schedules one thread differently from
/// another, so the value is kept process-wide. The priority is clamped into the
/// policy's range instead of being rejected, which keeps `pthread_setschedparam
/// (pthread_self(), SCHED_FIFO, {0})` (used by several test programs to probe
/// privileges) working.
fn set_sched_policy(policy: usize, param_ptr: usize) -> AxResult<isize> {
    if !sched_policy_valid(policy) {
        return Err(AxError::InvalidInput);
    }
    let (min, max) = sched_priority_bounds(policy);
    let priority = read_sched_param(param_ptr)?.clamp(min, max);
    SCHED_POLICY.store(policy, Ordering::Relaxed);
    SCHED_PRIORITY.store(priority, Ordering::Relaxed);
    Ok(0)
}

fn sys_setscheduler(_pid: usize, policy: usize, param_ptr: usize) -> AxResult<isize> {
    set_sched_policy(policy, param_ptr)
}

fn sys_setparam(_pid: usize, param_ptr: usize) -> AxResult<isize> {
    set_sched_policy(SCHED_POLICY.load(Ordering::Relaxed), param_ptr)
}

fn sys_getscheduler(_pid: usize) -> AxResult<isize> {
    Ok(SCHED_POLICY.load(Ordering::Relaxed) as isize)
}

fn sys_getparam(_pid: usize, param_ptr: usize) -> AxResult<isize> {
    write_sched_param(param_ptr, SCHED_PRIORITY.load(Ordering::Relaxed))?;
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

static RNG_STATE: AtomicU64 = AtomicU64::new(0x9e37_79b9_7f4a_7c15);

fn sys_getrandom(buf_ptr: usize, len: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let guard = pcb.lock();
    let mut out = alloc::vec![0u8; len];
    let mut state = RNG_STATE.load(Ordering::Relaxed)
        ^ axhal::time::monotonic_time().as_nanos() as u64;
    for chunk in out.chunks_mut(8) {
        // xorshift64*, seeded from the monotonic clock on every call.
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let v = state.wrapping_mul(0x2545_f491_4f6c_dd1d).to_le_bytes();
        chunk.copy_from_slice(&v[..chunk.len()]);
    }
    RNG_STATE.store(state, Ordering::Relaxed);
    write_user_bytes(&guard, buf_ptr, &out)?;
    Ok(len as isize)
}


// ============================================================
// Helper functions
// ============================================================

/// Read a null-terminated string from user space.
fn read_user_string(
    pcb_guard: &axstd::sync::MutexGuard<'_, ProcessControlBlock>,
    ptr: usize,
    max_len: usize,
) -> AxResult<String> {
    let mut buf = alloc::vec![0u8; max_len];
    pcb_guard.aspace.lock().read(VirtAddr::from_usize(ptr), &mut buf)?;
    // Find null terminator
    let len = buf.iter().position(|&b| b == 0).unwrap_or(max_len);
    String::from_utf8(buf[..len].to_vec()).map_err(|_| AxError::InvalidInput)
}

/// Write a u32 value to user space.
fn write_user_u32(
    pcb_guard: &axstd::sync::MutexGuard<'_, ProcessControlBlock>,
    ptr: usize,
    val: u32,
) -> AxResult<()> {
    pcb_guard.aspace.lock().write(
        VirtAddr::from_usize(ptr),
        &val.to_le_bytes(),
    ).map_err(Into::into)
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
    if signum > 31 {
        return Err(AxError::InvalidInput);
    }

    let caller = current_tgid();
    let pid_i = pid as isize;

    // 阶段 8: the three "broadcast" forms of kill(2).
    if pid_i <= 0 {
        let pm = process::process_manager().lock();
        let targets: Vec<Pid> = if pid_i == -1 {
            // Everybody we are allowed to signal. Linux skips `init` (only a
            // privileged process may kill it) and, in practice, the caller.
            pm.all_pids()
                .into_iter()
                .filter(|&p| p != process::INIT_PID && p != caller)
                .collect()
        } else {
            let pgid = if pid == 0 {
                // Our own process group.
                pm.group_of(caller).map(|(pgid, _)| pgid).ok_or(AxError::NoSuchProcess)?
            } else {
                (-pid_i) as Pid
            };
            pm.pids_in_pgroup(pgid)
        };
        drop(pm);

        if targets.is_empty() {
            return Err(AxError::NoSuchProcess);
        }
        if signum == 0 {
            return Ok(0);
        }
        let mut delivered = false;
        for tgid in targets {
            if crate::task::send_signal_to_group(tgid, signum) {
                delivered = true;
            }
        }
        return if delivered {
            Ok(0)
        } else {
            Err(AxError::NoSuchProcess)
        };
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

    if signum == 0 {
        // Signal 0: just check if the process exists
        let exists = process::process_manager().lock().get(tgid).is_some();
        return if exists { Ok(0) } else { Err(AxError::NoSuchProcess) };
    }

    // Self-signalling works through the same broadcast: any thread of the group
    // (including the caller) may pick it up.
    if crate::task::send_signal_to_group(tgid, signum) {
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
    if signum > 31 {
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
    if crate::task::send_signal_to(tid, signum) {
        Ok(0)
    } else {
        Err(AxError::NoSuchProcess)
    }
}

/// sys_tkill: Send a signal to a single thread.
///
/// This is `tgkill` with the TID's own thread group; Linux deprecated `tkill`
/// in favour of `tgkill` because a TID may be recycled.
fn sys_tkill(tid: usize, signum: usize) -> AxResult<isize> {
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

/// sys_sigaction: Examine and change a signal action.
///
/// # Arguments
/// * `signum` - Signal number
/// * `act_ptr` - Pointer to new sigaction structure (0 = no change)
/// * `oldact_ptr` - Pointer to store old sigaction (0 = don't store)
///
/// Linux sigaction structure (RISC-V):
///   struct sigaction {
///       void (*sa_handler)(int);           // offset 0, 8 bytes
///       unsigned long sa_flags;            // offset 8, 8 bytes
///       void (*sa_restorer)(void);         // offset 16, 8 bytes
///       sigset_t sa_mask;                  // offset 24, 8 bytes
///   };
/// Total size: 32 bytes
fn sys_sigaction(signum: usize, act_ptr: usize, oldact_ptr: usize) -> AxResult<isize> {
    if signum == 0 || signum > 31 {
        return Err(AxError::InvalidInput);
    }

    // Cannot change action for SIGKILL or SIGSTOP
    if crate::task::signal_is_uncatchable(signum) {
        return Err(AxError::InvalidInput);
    }

    let pcb = current_pcb();
    let pcb_guard = pcb.lock();

    // glibc struct sigaction layout on RISC-V (total 32 bytes):
    //   offset 0:  sa_handler  (8 bytes, function pointer)
    //   offset 8:  sa_flags    (8 bytes, unsigned long)
    //   offset 16: sa_restorer (8 bytes, function pointer)
    //   offset 24: sa_mask     (8 bytes, sigset_t)

    // Save old action if requested
    if oldact_ptr != 0 {
        let actions = pcb_guard.signal_actions.lock();
        let old_action = &actions[signum - 1];
        let mut buf = [0u8; 32];
        buf[0..8].copy_from_slice(&(old_action.handler as u64).to_le_bytes());
        buf[8..16].copy_from_slice(&(old_action.flags as u64).to_le_bytes());
        buf[16..24].copy_from_slice(&(old_action.restorer as u64).to_le_bytes());
        buf[24..32].copy_from_slice(&old_action.mask.bits().to_le_bytes());
        pcb_guard.aspace.lock().write(VirtAddr::from_usize(oldact_ptr), &buf)?;
    }

    // Set new action if requested
    if act_ptr != 0 {
        let mut buf = [0u8; 32];
        pcb_guard.aspace.lock().read(VirtAddr::from_usize(act_ptr), &mut buf)?;
        let handler = u64::from_le_bytes(buf[0..8].try_into().unwrap()) as usize;
        let flags = u64::from_le_bytes(buf[8..16].try_into().unwrap()) as u32;
        let restorer = u64::from_le_bytes(buf[16..24].try_into().unwrap()) as usize;
        let mask_bits = u64::from_le_bytes(buf[24..32].try_into().unwrap());
        let mask = axtask::SigSet::from_bits(mask_bits);

        let mut actions = pcb_guard.signal_actions.lock();
        actions[signum - 1] = process::SigAction {
            handler,
            mask,
            flags,
            restorer,
        };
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
        pcb_guard.aspace.lock().write(
            VirtAddr::from_usize(oldset_ptr),
            &mask_u64.to_le_bytes(),
        )?;
    }

    // Set new mask if requested
    if set_ptr != 0 {
        let mut buf = [0u8; 8];
        pcb_guard.aspace.lock().read(VirtAddr::from_usize(set_ptr), &mut buf)?;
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
    let pending = pcb_guard.pending_signals.lock();
    let pending_u64 = pending.bits();
    pcb_guard.aspace.lock().write(
        VirtAddr::from_usize(set_ptr),
        &pending_u64.to_le_bytes(),
    )?;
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
fn sys_sigaltstack(ss_ptr: usize, old_ss_ptr: usize) -> AxResult<isize> {
    let pcb = current_pcb();
    let pcb_guard = pcb.lock();

    // glibc stack_t layout on RISC-V (total 24 bytes):
    //   offset 0:  ss_sp    (8 bytes, void*)
    //   offset 8:  ss_flags (8 bytes, int, but padded to 8 bytes on 64-bit)
    //   offset 16: ss_size  (8 bytes, size_t)

    // Save old sigaltstack if requested
    if old_ss_ptr != 0 {
        let sig_stack = pcb_guard.sig_stack.lock();
        let mut buf = [0u8; 24];
        buf[0..8].copy_from_slice(&(sig_stack.base as u64).to_le_bytes());
        buf[8..16].copy_from_slice(&(sig_stack.flags as i64).to_le_bytes());
        buf[16..24].copy_from_slice(&(sig_stack.size as u64).to_le_bytes());
        pcb_guard.aspace.lock().write(VirtAddr::from_usize(old_ss_ptr), &buf)?;
    }

    // Set new sigaltstack if requested
    if ss_ptr != 0 {
        let mut buf = [0u8; 24];
        pcb_guard.aspace.lock().read(VirtAddr::from_usize(ss_ptr), &mut buf)?;
        let base = u64::from_le_bytes(buf[0..8].try_into().unwrap()) as usize;
        let flags = u64::from_le_bytes(buf[8..16].try_into().unwrap()) as i32 as u32;
        let size = u64::from_le_bytes(buf[16..24].try_into().unwrap()) as usize;

        // SS_DISABLE = 2
        if flags & 2 != 0 {
            // Disable the signal stack
            let mut sig_stack = pcb_guard.sig_stack.lock();
            sig_stack.base = 0;
            sig_stack.size = 0;
            sig_stack.flags = 2; // SS_DISABLE
        } else {
            // Check if currently on sigaltstack (SS_ONSTACK = 1)
            // If so, we can't change it (EPERM)
            let sig_stack = pcb_guard.sig_stack.lock();
            if sig_stack.flags & 1 != 0 {
                return Err(AxError::PermissionDenied);
            }
            drop(sig_stack);

            let mut sig_stack = pcb_guard.sig_stack.lock();
            sig_stack.base = base;
            sig_stack.size = size;
            sig_stack.flags = 0;
        }
    }

    Ok(0)
}
use memory_addr::MemoryAddr;
