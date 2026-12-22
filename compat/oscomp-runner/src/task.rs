
//! Task management helpers for multi-process support.
//!
//! This module provides functions for managing the relationship between
//! ArceOS tasks (threads) and processes, including signal handling,
//! trap context access, and process lifecycle management.

extern crate alloc;

use alloc::sync::Arc;
use axerrno::AxResult;
use memory_addr::VirtAddr;

use axtask::TaskExtRef;
use crate::process::{self, Pid, ProcessControlBlock, layout};
use crate::trap::TrapContext;

// ============================================================
// Signal constants (Linux signal numbers for RISC-V)
// ============================================================

/// Signal numbers matching Linux RISC-V ABI.
pub const SIGHUP:    usize = 1;
pub const SIGINT:    usize = 2;
pub const SIGQUIT:   usize = 3;
pub const SIGILL:    usize = 4;
pub const SIGTRAP:   usize = 5;
pub const SIGABRT:   usize = 6;
pub const SIGBUS:    usize = 7;
pub const SIGFPE:    usize = 8;
pub const SIGKILL:   usize = 9;
pub const SIGUSR1:   usize = 10;
pub const SIGSEGV:   usize = 11;
pub const SIGUSR2:   usize = 12;
pub const SIGPIPE:   usize = 13;
pub const SIGALRM:   usize = 14;
pub const SIGTERM:   usize = 15;
pub const SIGSTKFLT: usize = 16;
pub const SIGCHLD:   usize = 17;
pub const SIGCONT:   usize = 18;
pub const SIGSTOP:   usize = 19;
pub const SIGTSTP:   usize = 20;
pub const SIGTTIN:   usize = 21;
pub const SIGTTOU:   usize = 22;
pub const SIGURG:    usize = 23;
pub const SIGXCPU:   usize = 24;
pub const SIGXFSZ:   usize = 25;
pub const SIGVTALRM: usize = 26;
pub const SIGPROF:   usize = 27;
pub const SIGWINCH:  usize = 28;
pub const SIGIO:     usize = 29;
pub const SIGPWR:    usize = 30;
pub const SIGSYS:    usize = 31;

/// SIG_DFL: default signal handler.
pub const SIG_DFL: usize = 0;
/// SIG_IGN: ignore signal.
pub const SIG_IGN: usize = 1;

/// Default actions for signals.
/// Returns true if the signal causes process termination.
pub fn signal_default_terminates(signum: usize) -> bool {
    matches!(signum,
        SIGHUP | SIGINT | SIGQUIT | SIGILL | SIGTRAP | SIGABRT |
        SIGBUS | SIGFPE | SIGKILL | SIGUSR1 | SIGSEGV | SIGUSR2 |
        SIGPIPE | SIGALRM | SIGTERM | SIGSTKFLT | SIGXCPU | SIGXFSZ |
        SIGVTALRM | SIGPROF | SIGIO | SIGPWR | SIGSYS | 32..=64
    )
}

/// Signals that cannot be caught, blocked, or ignored.
pub fn signal_is_uncatchable(signum: usize) -> bool {
    signum == SIGKILL || signum == SIGSTOP
}

/// Convert a signal number to a bit in the signal bitmask.
pub fn signal_to_bit(signum: usize) -> u64 {
    if signum == 0 || signum > 64 { 0 } else { 1u64 << (signum - 1) }
}

// ============================================================
// Current process helpers
// ============================================================

/// Get the PID of the current task.
pub fn current_pid() -> Pid {
    let task = axtask::current();
    axtask::TaskExtRef::<crate::TaskExtImpl>::task_ext(&*task).pid
}

/// Get the TID (thread ID) of the current task.
///
/// 阶段 5：每个线程都有自己的 PCB，所以 `tid` 就是该 PCB 的 `pid`；进程级的
/// 标识请用 [`current_tgid`]。
pub fn current_tid() -> Pid {
    let task = axtask::current();
    axtask::TaskExtRef::<crate::TaskExtImpl>::task_ext(&*task).tid
}

/// Get the TGID (thread-group ID, i.e. the PID of the process) of the current
/// task.
///
/// `getpid()` reports this value; for an ordinary single-threaded process it
/// equals [`current_pid`]. Must not be called from a kernel task without a PCB
/// (it panics, exactly like [`current_pcb`]).
pub fn current_tgid() -> Pid {
    current_pcb().lock().tgid
}

/// Get the PID of the current task, or `None` if the current kernel task is
/// not bound to any process (e.g. `idle`, the test runner task, `gc`).
pub fn try_current_pid() -> Option<Pid> {
    let task = axtask::current();
    task_pid(&task)
}

/// The PID bound to `task`, or `None` for kernel tasks without a process.
fn task_pid(task: &axtask::TaskInner) -> Option<Pid> {
    // SAFETY: `task_ext_ptr()` only reads a pointer; it is null when no task
    // extension has been installed for this task.
    let ptr = unsafe { task.task_ext_ptr() };
    if ptr.is_null() {
        None
    } else {
        Some(axtask::TaskExtRef::<crate::TaskExtImpl>::task_ext(task).pid)
    }
}

/// Task switch hook registered by `main()`: prints `from_pid -> to_pid`.
///
/// It is called by `axtask` right before every real context switch. Kernel
/// tasks without a process are shown by name (`idle`/`test_runner`/`gc`/...).
pub fn log_task_switch(prev: &axtask::TaskInner, next: &axtask::TaskInner) {
    match (task_pid(prev), task_pid(next)) {
        (Some(from), Some(to)) => crate::trace_log!("switch: pid{} -> pid{}", from, to),
        (Some(from), None) => crate::trace_log!("switch: pid{} -> {}", from, next.name()),
        (None, Some(to)) => crate::trace_log!("switch: {} -> pid{}", prev.name(), to),
        (None, None) => crate::trace_log!("switch: {} -> {}", prev.name(), next.name()),
    }
}

/// Get the PCB of the current process.
pub fn current_pcb() -> Arc<axstd::sync::Mutex<ProcessControlBlock>> {
    let pid = current_pid();
    process::process_manager().lock().get(pid)
        .expect("Current process not found in process manager")
}

/// Raw pointer to the task extension of the current task.
///
/// The extension is a stable heap allocation owned by the task (`axtask`
/// allocates it separately from the `TaskInner`), so the pointer stays valid
/// for the entire life of the task, including across task switches.
///
/// # Panics
///
/// Panics if the current kernel task has no task extension (e.g. the `idle`
/// task or the runner's own kernel task), which would be a programming error:
/// trap handling is only reachable from user-mode tasks.
fn current_task_ext_ptr() -> *mut crate::TaskExtImpl {
    let task = axtask::current();
    // SAFETY: `task_ext_ptr()` only reads the extension pointer out of the
    // task control block; it is null when no extension has been installed.
    let ptr = unsafe { task.task_ext_ptr() } as *mut crate::TaskExtImpl;
    assert!(!ptr.is_null(), "current task has no task extension");
    ptr
}

#[cfg(target_arch = "loongarch64")]
pub(crate) fn record_core_trap(info: crate::trap::CoreTrap) {
    // SAFETY: only the current user task accesses this distinct extension field.
    unsafe { (*current_task_ext_ptr()).core_trap = info }
}

#[cfg(target_arch = "loongarch64")]
pub(crate) fn core_trap() -> crate::trap::CoreTrap {
    // SAFETY: the extension belongs to this task and the snapshot is copied.
    unsafe { (*current_task_ext_ptr()).core_trap }
}

/// View a `TrapContext` as a mutable byte slice (for `AddrSpace::read`).
///
/// # Safety
///
/// `cx` must be valid for writes of `size_of::<TrapContext>()` bytes and must
/// not be aliased for the duration of the returned slice.
unsafe fn trap_cx_as_bytes_mut(cx: &mut TrapContext) -> &mut [u8] {
    // SAFETY: `TrapContext` is `#[repr(C)]`, hence contiguous.
    unsafe {
        core::slice::from_raw_parts_mut(
            cx as *mut TrapContext as *mut u8,
            core::mem::size_of::<TrapContext>(),
        )
    }
}

/// View a `TrapContext` as a byte slice (for `AddrSpace::write`).
fn trap_cx_as_bytes(cx: &TrapContext) -> &[u8] {
    // SAFETY: `TrapContext` is `#[repr(C)]`, hence contiguous.
    unsafe {
        core::slice::from_raw_parts(
            cx as *const TrapContext as *const u8,
            core::mem::size_of::<TrapContext>(),
        )
    }
}

/// Get the trap context of the current task, loading it from its user page.
///
/// The context is cached inside this task's own `TaskExtImpl`, so a syscall
/// that blocks and switches to another task can never clobber it (this was the
/// root cause of the sporadic corruption when the cache was a global buffer).
///
/// After modifying the returned context, call `write_current_trap_cx()`
/// to persist the changes back to the user trap-context page.
pub fn current_trap_cx() -> &'static mut TrapContext {
    let ext = current_task_ext_ptr();
    // SAFETY: the extension is a stable heap allocation owned by this task and
    // this is single-core, so nothing else can alias this task's cache here.
    let va = unsafe { (*ext).trap_ctx_vaddr };
    let aspace = {
        let pcb = current_pcb();
        let pcb_guard = pcb.lock();
        pcb_guard.aspace.clone()
    };
    let aspace = aspace.lock();
    // SAFETY: as above; `ext` remains valid across the read.
    unsafe {
        aspace
            .read(va, trap_cx_as_bytes_mut(&mut (*ext).trap_cx))
            .unwrap();
        &mut (*ext).trap_cx
    }
}

/// Borrow the saved register image without reloading its backing page.
#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
pub(crate) fn cached_trap_cx_mut() -> &'static mut TrapContext {
    let ext = current_task_ext_ptr();
    // Only the running task accesses its own cache.
    unsafe { &mut (*ext).trap_cx }
}

/// Return the trap context currently cached by the trap handler.
///
/// Unlike `current_trap_cx()`, this does not re-read the stale user page, so
/// fork/clone observe `sepc` after the `ecall` and the current syscall
/// argument registers.
pub fn current_trap_cx_cached() -> &'static TrapContext {
    let ext = current_task_ext_ptr();
    // SAFETY: see `current_task_ext_ptr()`.
    unsafe { &(*ext).trap_cx }
}

/// Write the current task's cached trap context back to its user page.
///
/// Must be called after modifying the context returned by `current_trap_cx()`
/// so that `trap_return()` -> `__restore` picks up the changes.
pub fn write_current_trap_cx() {
    let ext = current_task_ext_ptr();
    // SAFETY: see `current_task_ext_ptr()`.
    let va = unsafe { (*ext).trap_ctx_vaddr };
    let aspace = {
        let pcb = current_pcb();
        let pcb_guard = pcb.lock();
        pcb_guard.aspace.clone()
    };
    let mut aspace = aspace.lock();
    // SAFETY: see `current_task_ext_ptr()`.
    unsafe {
        let _ = aspace.write(va, trap_cx_as_bytes(&(*ext).trap_cx));
    }
}

/// Get the user-space virtual address of the current task's trap context page.
pub fn current_trap_cx_user_va() -> usize {
    let ext = current_task_ext_ptr();
    // SAFETY: see `current_task_ext_ptr()`.
    unsafe { (*ext).trap_ctx_vaddr.as_usize() }
}

/// Point the current task at the trap-context page located at `vaddr`.
///
/// Used by `execve` (the new address space maps the page at the default
/// location again) and by `clone` for `CLONE_THREAD` (one page per thread).
pub fn set_current_trap_ctx_vaddr(vaddr: VirtAddr) {
    let ext = current_task_ext_ptr();
    // SAFETY: see `current_task_ext_ptr()`.
    unsafe { (*ext).trap_ctx_vaddr = vaddr };
}

/// Release the shared-address-space slot after the final trap for this image.
/// A process leader's fixed page belongs to the address space itself.
pub fn release_current_thread_trap_page(pcb: &ProcessControlBlock) {
    let addr = VirtAddr::from_usize(current_trap_cx_user_va());
    if addr != layout::trap_context_base() {
        let _ = pcb.aspace.lock().unmap(addr, memory_addr::PAGE_SIZE_4K);
    }
}

/// Get the current user page table token (satp value).
pub fn current_user_token() -> usize {
    let pcb = current_pcb();
    let pcb_guard = pcb.lock();

    let root = pcb_guard.page_table_root.lock();
    let root_pa = *root as usize;
    // RISC-V `satp` is mode|ASID|PPN; LoongArch writes the page-table root
    // *address* straight into `PGDL` (the low 12 bits must be zero, which is
    // guaranteed by the page alignment of the root table).
    #[cfg(target_arch = "riscv64")]
    {
        let ppn = root_pa >> 12;
        (8usize << 60) | ppn
    }
    #[cfg(not(target_arch = "riscv64"))]
    {
        root_pa
    }
}

// ============================================================
// Signal handling
// ============================================================

/// Add a signal to the current process's pending set.
pub fn current_add_signal(signum: usize) {
    if signum == 0 || signum > 64 { return; }
    let pcb = current_pcb();
    let pcb_guard = pcb.lock();
    let mut pending = pcb_guard.pending_signals.lock();
    pending.add(signum as i32);
    axlog::debug!("Signal {} delivered to pid {}, pending={:#x}", signum, current_pid(), pending.bits());
}

/// Apply group effects that occur when a job-control signal is generated.
/// The terminal stop signals may be blocked, caught, or ignored; their default
/// action is evaluated at delivery. SIGSTOP cannot be caught or blocked.
fn prepare_job_signal(tgid: Pid, signum: usize) -> bool {
    if signum == SIGCONT {
        continue_group(tgid);
    } else if signal_stops(signum) {
        let members = process::process_manager().lock().threads_of(tgid);
        let mut traced = false;
        for (_, member) in &members {
            let guard = member.lock();
            traced |= guard.model.ptrace.observes_signal_delivery();
            guard.pending_signals.lock().remove(SIGCONT as i32);
            guard.model.rt_pending.lock().clear(SIGCONT as i32);
        }
        if signum == SIGSTOP && !traced {
            stop_group(tgid, signum);
            return true;
        }
    }
    false
}

pub fn send_signal_to(pid: Pid, signum: usize) -> bool {
    send_signal_info_to(pid, signum, None).is_ok()
}

pub fn pending_limit(pcb: &ProcessControlBlock) -> u64 {
    pcb.model.rlimits.lock().get(crate::cred::RLIMIT_SIGPENDING).unwrap().cur
}

/// The ordinary return path can skip signal disposition and job-control work
/// if neither the task nor the group has an event to handle.
#[cfg(target_arch = "riscv64")]
pub(crate) fn user_return_work_pending() -> bool {
    let pcb = current_pcb();
    let task = pcb.lock();
    if task.model.stop_signal != 0 || task.model.ptrace.tracer.is_some()
        || task.model.ptrace.stop != crate::cred::TraceStop::None
        || matches!(task.state, process::ProcessState::Stopped | process::ProcessState::Traced)
        || task.pending_signals.lock().bits() != 0
    {
        return true;
    }
    let group = task.thread_group.lock();
    group.exit_requested().is_some() || group.shared_pending.bits() != 0
}

pub fn pending_bits(pcb: &ProcessControlBlock) -> u64 {
    pcb.pending_signals.lock().bits() | pcb.thread_group.lock().shared_pending.bits()
}

pub fn take_pending(pcb: &ProcessControlBlock, wanted: u64) -> Option<crate::cred::SigInfo> {
    let mut private = pcb.pending_signals.lock();
    let bits = private.bits() & wanted;
    if bits != 0 {
        let signo = bits.trailing_zeros() as i32 + 1;
        let mut queue = pcb.model.rt_pending.lock();
        let info = queue.take(signo).unwrap_or_else(|| crate::cred::SigInfo::user(signo, 0, 0));
        if queue.bits() & signal_to_bit(signo as usize) == 0 { private.remove(signo); }
        return Some(info);
    }
    let mut group = pcb.thread_group.lock();
    let bits = group.shared_pending.bits() & wanted;
    if bits == 0 { return None; }
    group.shared_pending.take(bits.trailing_zeros() as i32 + 1)
}

pub(crate) fn enqueue_private(pcb: &ProcessControlBlock, info: crate::cred::SigInfo) -> AxResult<()> {
    let mut pending = pcb.pending_signals.lock();
    if info.signo < 32 && pending.contains(info.signo) { return Ok(()); }
    pcb.model.rt_pending.lock().enqueue(info, pcb.model.cred.uid, pending_limit(pcb))?;
    pending.add(info.signo);
    Ok(())
}

pub fn send_signal_info_to(pid: Pid, signum: usize, info: Option<crate::cred::SigInfo>) -> AxResult<()> {
    use axerrno::AxError;
    if signum == 0 || signum > 64 { return Err(AxError::InvalidInput); }
    let pcb = process::process_manager().lock().get(pid).ok_or(AxError::NoSuchProcess)?;
    let tgid = pcb.lock().tgid;
    if prepare_job_signal(tgid, signum) { return Ok(()); }
    let g = pcb.lock();
    if g.state == process::ProcessState::Exited { return Err(AxError::NoSuchProcess); }
    if let Some(info) = info {
        let handler = g.signal_actions.lock()[signum - 1].handler;
        if handler == SIG_IGN && !g.model.ptrace.observes_signal_delivery() && !g.signal_mask.lock().contains(signum as i32) { return Ok(()); }
        enqueue_private(&g, info)?;
    } else {
        g.pending_signals.lock().add(signum as i32);
    }
    let wait = g.wait_queue.clone();
    drop(g);
    wait.notify_all(true);
    Ok(())
}

pub fn send_group_info(tgid: Pid, info: crate::cred::SigInfo) -> AxResult<()> {
    use axerrno::AxError;
    let members = process::process_manager().lock().threads_of(tgid);
    let Some((_, leader)) = members.first() else { return Err(AxError::NoSuchProcess); };
    if prepare_job_signal(tgid, info.signo as usize) { return Ok(()); }
    let (group, uid, limit, handler) = {
        let pcb = leader.lock();
        let handler = pcb.signal_actions.lock()[info.signo as usize - 1].handler;
        (pcb.thread_group.clone(), pcb.model.cred.uid, pending_limit(&pcb), handler)
    };
    let recipient = members.iter().find(|(_, task)| {
        let pcb = task.lock();
        pcb.state != process::ProcessState::Exited && !pcb.signal_mask.lock().contains(info.signo)
    });
    if handler == SIG_IGN && recipient.is_some_and(|(_, task)| !task.lock().model.ptrace.observes_signal_delivery()) { return Ok(()); }
    {
        let mut group = group.lock();
        // kill is allowed to observe a zombie before wait reaps its PID.
        // There is no recipient left, so do not allocate queued information.
        if group.threads.is_empty() { return Ok(()); }
        group.shared_pending.enqueue(info, uid, limit)?;
    }
    // Blocking waits can be interrupted immediately. Synchronous signal
    // consumers may claim shared pending information from any group member.
    if let Some((_, task)) = recipient {
        let pcb = task.lock();
        pcb.pending_signals.lock().interrupt_io();
        let wait = pcb.wait_queue.clone();
        drop(pcb);
        wait.notify_all(true);
    }
    Ok(())
}

/// Send a signal to every thread of the thread group `tgid` (组播).
///
/// 阶段 5：Linux 把信号分成"进程定向"和"线程定向"两种。`kill()` 是前者：
/// 内核把它挂到进程上，由任意一个没屏蔽它的线程取走。本实现的
/// `pending_signals` 是按线程（按 PCB）存的，所以进程定向投递就实现为向组内
/// **每个线程广播**一份，保证总有线程会在自己的 trap 返回路径上处理它。
/// 线程定向投递（`tgkill`/`tkill`）仍然走 [`send_signal_to`]，只投给指定 TID。
///
/// Returns `true` if the group had at least one thread.
pub fn send_signal_to_group(tgid: Pid, signum: usize) -> bool {
    if signum == 0 || signum > 64 { return false; }
    let threads = process::process_manager().lock().threads_of(tgid);
    if threads.is_empty() {
        return false;
    }

    if prepare_job_signal(tgid, signum) { return true; }

    for (tid, pcb) in &threads {
        let pcb_guard = pcb.lock();
        let mut pending = pcb_guard.pending_signals.lock();
        pending.add(signum as i32);
        axlog::debug!(
            "Signal {} broadcast to tid {} of group {}, pending={:#x}",
            signum, tid, tgid, pending.bits()
        );
    }
    true
}

/// Deliver one process-directed child exit notification. If all live
/// threads block it, keep it pending on a member until its mask changes.
pub fn notify_parent_exit(parent: Pid, signum: usize) {
    let members = process::process_manager().lock().threads_of(parent);
    let mut blocked = None;
    for (_, member) in members {
        let pcb = member.lock();
        if pcb.state == process::ProcessState::Exited { continue; }
        if !pcb.signal_mask.lock().contains(signum as i32) {
            let action = pcb.signal_actions.lock()[signum - 1];
            if !pcb.model.ptrace.observes_signal_delivery() && (action.handler == SIG_IGN || action.handler == SIG_DFL && signum == SIGCHLD) {
                return;
            }
            pcb.pending_signals.lock().add(signum as i32);
            return;
        }
        blocked.get_or_insert_with(|| member.clone());
    }
    if let Some(member) = blocked {
        member.lock().pending_signals.lock().add(signum as i32);
    }
}

/// `Some(exit_code)` when `exit_group()` doomed the current thread group.
///
/// Checked by the trap handler before returning to user mode: once the group is
/// marked, no thread of it may execute user code again (Linux uses an internal
/// `SIGKILL` for this). A thread that is blocked inside a syscall only notices
/// when it gets back to the trap handler -- that is the documented limitation of
/// this simplified `exit_group`.
pub fn pending_group_exit_code() -> Option<i32> {
    let pcb = current_pcb();
    let group = pcb.lock().thread_group.clone();
    group.lock().exit_requested()
}

/// Check if the current process has any deliverable (pending & unblocked) signals.
///
/// Returns `Some(signum)` if there is a signal to deliver,
/// `None` if no signals are pending or all are blocked.
pub fn check_signals_of_current() -> Option<usize> {
    let pcb = current_pcb();
    let pcb_guard = pcb.lock();
    let pending = axtask::SigSet::from_bits(pending_bits(&pcb_guard));
    let mask = pcb_guard.signal_mask.lock();

    // Signals that are pending and not blocked
    let deliverable = pending.difference(&mask);

    if deliverable.is_empty() {
        return None;
    }

    // Find the lowest-numbered deliverable signal
    let sig = deliverable.first();
    if sig > 0 {
        Some(sig as usize)
    } else {
        None
    }
}

/// Check if the current process has fatal pending signals that should cause exit.
/// This is used for signals with default action = terminate and no handler registered.
///
/// Returns `Some((signum, exit_code))` if the process should be killed.
pub fn check_fatal_signals() -> Option<(usize, i32)> {
    let pcb = current_pcb();
    let pcb_guard = pcb.lock();
    let pending = axtask::SigSet::from_bits(pending_bits(&pcb_guard));
    let mask = pcb_guard.signal_mask.lock();
    let actions = pcb_guard.signal_actions.lock();

    let deliverable = pending.difference(&mask);

    for signum in 1..=process::MAX_SIGNUM {
        if deliverable.contains(signum as i32) {
            let action = &actions[signum - 1];
            if action.handler == SIG_DFL {
                // Default action
                if signal_default_terminates(signum) {
                    return Some((signum, 128 + signum as i32));
                }
            }
            // If handler is SIG_IGN or user handler, it won't cause exit here
        }
    }
    None
}

fn signal_has_user_handler(handler: usize) -> bool {
    !matches!(handler, SIG_DFL | SIG_IGN)
}

pub fn current_catches_signal(signum: usize) -> bool {
    let pcb = current_pcb();
    let guard = pcb.lock();
    let action = guard.signal_actions.lock()[signum - 1];
    signal_has_user_handler(action.handler) && !guard.signal_mask.lock().contains(signum as i32)
}

/// Whether an unmasked signal will be handled on return to user mode.
pub fn has_interrupting_signal() -> bool {
    let pcb = current_pcb();
    let guard = pcb.lock();
    let pending = axtask::SigSet::from_bits(pending_bits(&guard));
    let mask = guard.signal_mask.lock();
    let actions = guard.signal_actions.lock();
    let deliverable = pending.difference(&mask);
    actions.iter().enumerate().any(|(index, action)| {
        let signum = index + 1;
        deliverable.contains(signum as i32)
            && (guard.model.ptrace.observes_signal_delivery() || signal_has_user_handler(action.handler)
                || (action.handler == SIG_DFL && (signal_default_terminates(signum) || signal_stops(signum))))
    })
}

/// A debugger observes a dequeued, unblocked signal before its disposition.
/// None selects the ordinary signal path. Some(true) means a handler frame was installed.
#[cfg(target_arch = "riscv64")]
pub fn deliver_traced_signal(restart: Option<(usize, usize)>) -> Option<bool> {
    let pcb = current_pcb();
    if !pcb.lock().model.ptrace.is_traced() { return None; }
    flush_kernel_ticks();
    stop_self_if_requested();
    loop {
        let (tracer, tid, uid, from_group, info) = {
            let mut task = pcb.lock();
            let tracer = task.model.ptrace.tracer?;
            let ready = pending_bits(&task) & !task.signal_mask.lock().bits();
            if ready & signal_to_bit(SIGKILL) != 0 {
                drop(task);
                exit_current_and_run_next_by_signal(SIGKILL);
            }
            let from_group = task.pending_signals.lock().bits() & ready == 0;
            let Some(info) = take_pending(&task, ready) else { return Some(false); };
            let sig = info.signo as usize;
            task.model.ptrace.stop = crate::cred::TraceStop::Signal(sig);
            task.model.ptrace.stop_signal = sig;
            task.model.ptrace.delivery = Some(info);
            task.model.ptrace.resume_signal = sig;
            task.model.stop_reported = false;
            task.state = process::ProcessState::Traced;
            (tracer, task.pid, task.model.cred.uid, from_group, info)
        };
        let tracer_task = process::process_manager().lock().get(tracer);
        let mut tracer_uid = 0;
        let mut tracer_tgid = tracer;
        if let Some(tracer_task) = tracer_task {
            let parent = tracer_task.lock();
            tracer_uid = parent.model.cred.uid;
            tracer_tgid = parent.tgid;
            let action = parent.signal_actions.lock()[SIGCHLD - 1];
            let notify = action.flags & 1 == 0 && (signal_has_user_handler(action.handler)
                || parent.signal_mask.lock().contains(SIGCHLD as i32) || parent.model.ptrace.is_traced());
            drop(parent);
            if notify {
                let chld = crate::cred::SigInfo::new(SIGCHLD as i32, 4, info.signo as usize, tid as i32, uid);
                let _ = send_group_info(tracer_tgid, chld);
            }
        }
        wake_waiter(tracer_tgid);
        stop_self_if_requested();
        let mut task = pcb.lock();
        let signal = task.model.ptrace.resume_signal;
        task.model.ptrace.delivery = None;
        if signal == 0 { continue; }
        let info = if signal == info.signo as usize { info } else {
            crate::cred::SigInfo::user(signal as i32, tracer as i32, tracer_uid)
        };
        if task.signal_mask.lock().contains(signal as i32) {
            if from_group {
                let limit = pending_limit(&task);
                let _ = task.thread_group.lock().shared_pending.enqueue(info, uid, limit);
            } else {
                let _ = enqueue_private(&task, info);
            }
            continue;
        }
        let handler = task.signal_actions.lock()[signal - 1].handler;
        if signal_has_user_handler(handler) {
            drop(task);
            let cx = current_trap_cx();
            return Some(install_caught_signal(pcb.lock(), cx, restart, info));
        }
        let tgid = task.tgid;
        drop(task);
        if handler == SIG_DFL {
            if signal_default_terminates(signal) { exit_current_and_run_next_by_signal(signal); }
            if signal_stops(signal) { stop_group(tgid, signal); stop_self_if_requested(); }
        }
    }
}

/// Deliver a signal to the current process by modifying the trap context
/// to jump to the signal handler.
///
/// This sets up the user stack with the signal frame and modifies the
/// trap context so that on return to user mode, execution goes to the
/// signal handler.
///
/// Returns `true` if a signal was delivered, `false` otherwise.
pub fn deliver_signal(trap_cx: &mut TrapContext, restart_wait: Option<(usize, usize)>) -> bool {
    let pcb = current_pcb();
    let pcb_guard = pcb.lock();
    let available = pending_bits(&pcb_guard) & !pcb_guard.signal_mask.lock().bits();
    if available == 0 { return false; }
    let mut caught = 0u64;
    {
        let actions = pcb_guard.signal_actions.lock();
        let mut bits = available;
        while bits != 0 {
            let index = bits.trailing_zeros() as usize;
            bits &= bits - 1;
            let signo = index + 1;
            let handler = actions[index].handler;
            if signal_has_user_handler(handler) {
                caught |= signal_to_bit(signo);
            } else if handler == SIG_IGN || (!signal_default_terminates(signo) && !signal_stops(signo)) {
                pcb_guard.pending_signals.lock().remove(signo as i32);
                pcb_guard.model.rt_pending.lock().clear(signo as i32);
                pcb_guard.thread_group.lock().shared_pending.clear(signo as i32);
            }
        }
    }
    let Some(info) = take_pending(&pcb_guard, caught) else { return false; };
    install_caught_signal(pcb_guard, trap_cx, restart_wait, info)
}

fn install_caught_signal(mut pcb_guard: axstd::sync::MutexGuard<'_, ProcessControlBlock>,
    trap_cx: &mut TrapContext, restart_wait: Option<(usize, usize)>, info: crate::cred::SigInfo) -> bool {
    const SA_RESTART: u32 = 0x10000000;
    let signum = info.signo as usize;

    // Get the signal action
    let action = {
        let actions = pcb_guard.signal_actions.lock();
        actions[signum - 1]
    };

    // Save the original signal mask BEFORE modifying it
    let orig_mask = pcb_guard.suspend_saved_mask.take()
        .unwrap_or_else(|| pcb_guard.signal_mask.lock().bits());

    // Block the signal during handler execution (and the action's mask)
    {
        let mut mask = pcb_guard.signal_mask.lock();
        let mut combined = mask.bits() | action.mask.bits();
        if action.flags & 0x40000000 == 0 { // SA_NODEFER
            combined |= signal_to_bit(signum);
        }
        mask.set_bits(combined & !(signal_to_bit(SIGKILL) | signal_to_bit(SIGSTOP)));
    }

    #[cfg(target_arch = "riscv64")]
    {
        let restart = restart_wait.filter(|_| action.flags & SA_RESTART != 0);
        if crate::rv64_signal::install(&pcb_guard, trap_cx, signum, info, orig_mask, restart, action).is_err() {
            drop(pcb_guard);
            exit_current_and_run_next_by_signal(SIGSEGV);
        }
        true
    }

    #[cfg(not(target_arch = "riscv64"))]
    install_legacy_signal_frame(pcb_guard, trap_cx, signum, orig_mask, action, restart_wait)
}

#[cfg(not(target_arch = "riscv64"))]
fn install_legacy_signal_frame(
    pcb_guard: axstd::sync::MutexGuard<'_, ProcessControlBlock>,
    trap_cx: &mut TrapContext, signum: usize, orig_mask: u64, action: process::SigAction,
    restart_wait: Option<(usize, usize)>,
) -> bool {
    const SA_RESTART: u32 = 0x10000000;
    // Set up the signal frame on the user stack
    // We push a sigframe structure onto the user stack that contains:
    // - The original trap context (so we can restore it on sigreturn)
    // - The signal number
    // - The original signal mask (before blocking)
    // - A return address pointing to the sigreturn trampoline

    let user_sp = trap_cx.x[2]; // current user stack pointer

    // Determine which stack to use
    let sig_stack_info = pcb_guard.sig_stack.lock();
    let use_sig_stack = sig_stack_info.flags & 1 == 0 // SS_ONSTACK is not set
        && sig_stack_info.flags & 2 == 0 // not SS_DISABLE
        && sig_stack_info.base != 0
        && action.flags & 0x08000000 != 0; // SA_ONSTACK flag is set

    let stack_top = if use_sig_stack {
        // Mark sigaltstack as SS_ONSTACK
        let mut sig_stack = pcb_guard.sig_stack.lock();
        sig_stack.flags |= 1; // SS_ONSTACK
        drop(sig_stack);
        sig_stack_info.base + sig_stack_info.size
    } else {
        user_sp
    };
    drop(sig_stack_info);

    // Align stack to 16 bytes
    let stack_top = stack_top & !0xf;

    // Signal frame layout on the user stack:
    //   [sigframe]
    //   - trap_context (original registers)
    //   - signum (8 bytes)
    //   - sigmask (8 bytes, original signal mask)
    //   - return address (8 bytes, points to sigreturn trampoline)
    //
    // The signal handler is called as: handler(signum, 0, 0)
    // On return, it jumps to the restorer or sigreturn trampoline.

    let sigframe_size = core::mem::size_of::<TrapContext>() + 3 * 8; // trap_cx + signum + sigmask + retaddr
    let sigframe_top = stack_top - sigframe_size;
    let sigframe_top = sigframe_top & !0xf; // align

    // Save the original trap context to the signal frame on the user stack
    let mut aspace = pcb_guard.aspace.lock();
    let sigframe_vaddr = VirtAddr::from_usize(sigframe_top);

    // Only the saved user frame restarts a wait interrupted by a handler
    // with SA_RESTART. Preserve the current context if writing the frame fails.
    let (resume_pc, resume_a0) = (trap_cx.sepc, trap_cx.x[10]);
    let restart_wait = restart_wait.filter(|_| action.flags & SA_RESTART != 0);
    if let Some((syscall_pc, original_a0)) = restart_wait {
        trap_cx.sepc = syscall_pc;
        trap_cx.x[10] = original_a0;
    }
    let saved = aspace.write(sigframe_vaddr, trap_cx_as_bytes(trap_cx));
    trap_cx.sepc = resume_pc;
    trap_cx.x[10] = resume_a0;
    if saved.is_err() {
        axlog::warn!("Failed to write signal frame to user stack");
        return false;
    }

    // Write signum after trap context
    let signum_offset = core::mem::size_of::<TrapContext>();
    let signum_bytes = (signum as u64).to_le_bytes();
    if aspace.write(VirtAddr::from_usize(sigframe_top + signum_offset), &signum_bytes).is_err() {
        return false;
    }

    // Write ORIGINAL signal mask (before blocking)
    let mask_bytes = orig_mask.to_le_bytes();
    let mask_offset = signum_offset + 8;
    if aspace.write(VirtAddr::from_usize(sigframe_top + mask_offset), &mask_bytes).is_err() {
        return false;
    }

    // Write return address (sigreturn trampoline)
    let sigreturn_addr = layout::sigtrampoline().as_usize();
    let retaddr_bytes = (sigreturn_addr as u64).to_le_bytes();
    let retaddr_offset = mask_offset + 8;
    if aspace.write(VirtAddr::from_usize(sigframe_top + retaddr_offset), &retaddr_bytes).is_err() {
        return false;
    }

    drop(aspace);
    drop(pcb_guard);

    // Modify the trap context to jump to the signal handler
    trap_cx.x[2] = sigframe_top; // sp = signal frame top
    trap_cx.x[10] = signum;      // a0 = signal number
    trap_cx.x[11] = 0;           // a1 = siginfo (null for now)
    trap_cx.x[12] = 0;           // a2 = ucontext (null for now)
    trap_cx.sepc = action.handler; // pc = signal handler

    if restart_wait.is_some() {
        crate::trace_log!("wait4: restart after caught signal {}", signum);
    }

    // Set ra to the restorer or sigreturn trampoline
    trap_cx.x[1] = if action.restorer != 0 {
        action.restorer
    } else {
        sigreturn_addr
    };

    axlog::debug!(
        "Signal {} delivered to pid {}, handler={:#x}, sp={:#x}",
        signum, current_pid(), action.handler, sigframe_top
    );

    true
}

/// Handle sigreturn from trap handler: restore the original trap context from the signal frame.
///
/// This is called from the trap handler after the sigreturn syscall modifies
/// the trap context. It reads the signal frame from the user stack and restores
/// the original context.
#[cfg(not(target_arch = "riscv64"))]
pub fn do_sigreturn(trap_cx: &mut TrapContext) {
    // The signal frame is at the current user sp
    let sigframe_top = trap_cx.x[2];

    let pcb = current_pcb();
    let pcb_guard = pcb.lock();
    let aspace = pcb_guard.aspace.lock();

    let sigframe_vaddr = VirtAddr::from_usize(sigframe_top);

    // Read the original trap context from the signal frame
    let mut trap_cx_bytes = alloc::vec![0u8; core::mem::size_of::<TrapContext>()];
    if aspace.read(sigframe_vaddr, &mut trap_cx_bytes).is_err() {
        axlog::warn!("Failed to read signal frame for sigreturn");
        return;
    }

    // Read the original signal mask (8 bytes)
    let mask_offset = core::mem::size_of::<TrapContext>() + 8; // after trap_cx + signum
    let mut mask_bytes = [0u8; 8];
    if aspace.read(VirtAddr::from_usize(sigframe_top + mask_offset), &mut mask_bytes).is_ok() {
        let orig_mask_bits = u64::from_le_bytes(mask_bytes);
        pcb_guard.signal_mask.lock().set_bits(orig_mask_bits);
    }

    // Clear SS_ONSTACK flag since we're returning from signal handler
    {
        let mut sig_stack = pcb_guard.sig_stack.lock();
        sig_stack.flags &= !1; // clear SS_ONSTACK
    }

    drop(aspace);
    drop(pcb_guard);

    // Restore the original trap context
    let saved_cx = unsafe {
        &*(trap_cx_bytes.as_ptr() as *const TrapContext)
    };

    // Restore all registers except kernel_satp, kernel_sp, trap_handler
    trap_cx.x = saved_cx.x;
    trap_cx.sstatus = saved_cx.sstatus;
    trap_cx.sepc = saved_cx.sepc;

    axlog::debug!("sigreturn: restored context for pid {}, pc={:#x}", current_pid(), trap_cx.sepc);
}

/// Handle sigreturn syscall: called from sys_sigreturn.
///
/// This reads the current trap context, finds the signal frame on the user stack,
/// and restores the original context. The trap context is also written back to
/// the trap context page so that trap_return picks it up.
#[cfg(target_arch = "riscv64")]
pub fn do_sigreturn_syscall() {
    let pcb = current_pcb();
    let cx = current_trap_cx();
    let restored = crate::rv64_signal::restore(&pcb.lock(), cx);
    if restored.is_err() {
        exit_current_and_run_next_by_signal(SIGSEGV);
    }
    write_current_trap_cx();
}

#[cfg(not(target_arch = "riscv64"))]
pub fn do_sigreturn_syscall() {
    // Each task has its own trap-context page; grab the address before taking
    // any lock so the value cannot change underneath us.
    let trap_ctx_va = VirtAddr::from_usize(current_trap_cx_user_va());
    let pcb = current_pcb();
    let pcb_guard = pcb.lock();

    // Read the current trap context from the trap context page
    let mut trap_cx_buf = alloc::vec![0u8; core::mem::size_of::<TrapContext>()];
    let mut aspace = pcb_guard.aspace.lock();
    if aspace.read(trap_ctx_va, &mut trap_cx_buf).is_err() {
        axlog::warn!("Failed to read trap context for sigreturn");
        return;
    }

    let trap_cx = unsafe {
        &mut *(trap_cx_buf.as_mut_ptr() as *mut TrapContext)
    };

    // The signal frame is at the current user sp
    let sigframe_top = trap_cx.x[2];

    // Read the original trap context from the signal frame
    let mut saved_cx_buf = alloc::vec![0u8; core::mem::size_of::<TrapContext>()];
    if aspace.read(VirtAddr::from_usize(sigframe_top), &mut saved_cx_buf).is_err() {
        axlog::warn!("Failed to read signal frame for sigreturn");
        return;
    }

    // Read the original signal mask (8 bytes)
    let mask_offset = core::mem::size_of::<TrapContext>() + 8; // after trap_cx + signum
    let mut mask_bytes = [0u8; 8];
    if aspace.read(VirtAddr::from_usize(sigframe_top + mask_offset), &mut mask_bytes).is_ok() {
        let orig_mask_bits = u64::from_le_bytes(mask_bytes);
        pcb_guard.signal_mask.lock().set_bits(orig_mask_bits);
    }

    // Clear SS_ONSTACK flag since we're returning from signal handler
    {
        let mut sig_stack = pcb_guard.sig_stack.lock();
        sig_stack.flags &= !1; // clear SS_ONSTACK
    }

    // Restore the original trap context and write it back to the trap context page
    let saved_cx = unsafe {
        &*(saved_cx_buf.as_ptr() as *const TrapContext)
    };

    // Copy the restored context into trap_cx_buf
    trap_cx.x = saved_cx.x;
    trap_cx.sstatus = saved_cx.sstatus;
    trap_cx.sepc = saved_cx.sepc;

    // Write the restored trap context back to the trap context page
    let _ = aspace.write(trap_ctx_va, &trap_cx_buf);

    axlog::debug!("sigreturn_syscall: restored context for pid {}, pc={:#x}", current_pid(), trap_cx.sepc);
}

// ============================================================
// Process lifecycle
// ============================================================

/// Clear the exiting thread's `clear_child_tid` word and wake its futex.
///
/// 阶段 6：this is the kernel half of `pthread_join()`. `pthread_create()` hands
/// the kernel the address of its "tid" word with `clone(CLONE_CHILD_CLEARTID)`,
/// a single-threaded program does the same with `set_tid_address()`, and the
/// joiner sleeps in `futex(addr, FUTEX_WAIT, tid)`. Completing the handshake
/// means storing `0` into that word and then waking a waiter there -- exactly
/// what Linux does in `mm_release()` -> `exit_clear_child_tid()`.
///
/// Called on **every** exit path (`exit`, `exit_group`, fatal signal) *before*
/// the PCB is marked as exited, so a joiner woken by [`process::mark_exited`]
/// (or by the last thread of its group dying) never observes a stale TID.
///
/// The address is user-controlled, so a failed store is only logged and never
/// fatal: an exiting thread must not be able to panic the kernel with a bogus
/// pointer (Linux ignores `put_user()` failures here as well). The pointer is
/// consumed on the way out, so a second exit hook cannot clear/wake twice.
pub fn clear_child_tid(pcb: &Arc<axstd::sync::Mutex<ProcessControlBlock>>) {
    let (tid, addr, aspace) = {
        let mut guard = pcb.lock();
        let addr = guard.clear_child_tid;
        guard.clear_child_tid = 0;
        (guard.pid, addr, guard.aspace.clone())
    };
    if addr == 0 || !process::has_vm_peer(tid, &aspace) {
        return;
    }

    // The word lives in the (shared) address space: write it with the aspace
    // lock only, no PCB lock is held here.
    let written = crate::syscall::write_tid(&mut aspace.lock(), addr, 0).is_ok();
    if !written {
        axlog::warn!(
            "[kernel] tid{} exit: cannot clear child tid word at {:#x}",
            tid,
            addr
        );
        return;
    }

    // Wake everybody waiting on the tid word: extra wakeups are harmless (the
    // waiters re-check the word), a missed one would hang `pthread_join()`.
    let woken = crate::syscall::futex_wake(&aspace, addr, usize::MAX);
    crate::trace_log!(
        "exit: tid{} cleared child tid word at {:#x}, woke {} waiter(s)",
        tid,
        addr,
        woken
    );
}

/// Exit the current **thread** with a normal exit status and schedule the next
/// task.
///
/// 阶段 5：退出的是调用者这一个线程。PCB 被标记为僵尸（对线程来说就是它自己
/// 那一个 PCB），父进程挂着的等待队列被唤醒，遗留的孩子过继给 init，回收器
/// 顺手清理（见 [`process::on_process_exit`]）。线程的 PCB 会立刻被回收
/// （线程不可被 `wait4()`）；leader 的 PCB 则留到最后一个线程退出，再由父进程
/// 的 `wait4()` / 回收器释放。
///
/// 阶段 6：退出前先做 `clear_child_tid` 握手（清 tid 字 + 唤醒 futex），这样
/// 卡在 `pthread_join()` 里的线程才能被叫醒。
///
/// 要结束整个进程请用 `exit_group()`（`sys_exit_group`）。
pub fn exit_current_and_run_next(exit_code: i32) -> ! {
    let pid = current_pid();
    axlog::info!("exit_current_and_run_next: pid={}, exit_code={}", pid, exit_code);
    crate::trace_log!(
        "exit_current_and_run_next: pid{} tid{} code={}",
        pid,
        current_tid(),
        exit_code
    );

    let pcb = current_pcb();
    crate::syscall::robust::cleanup(&pcb);
    clear_child_tid(&pcb);
    process::on_process_exit(pcb, exit_code, 0);

    // Exit the kernel task
    axtask::exit(exit_code);
}

/// Exit the current **thread** because a fatal signal killed it.
///
/// The `wait` status reported to the parent then has `WIFSIGNALED()` set and
/// `WTERMSIG()` equal to `signum` (see [`process::encode_wait_status`]); the
/// exit code keeps the `128 + signum` convention used by the test runner.
///
/// 阶段 5：致命信号只杀收到信号的那个线程（与 Linux 一致：信号是投递给某个
/// 线程的），整个进程是否随之结束由线程组里还有没有活着的线程决定。
///
/// 阶段 6：与正常退出一样先做 `clear_child_tid` 握手再发布退出状态，否则
/// `pthread_join()` 会永远等一个已经被信号杀掉的线程。
pub fn exit_current_and_run_next_by_signal(signum: usize) -> ! {
    let pid = current_pid();
    let exit_code = 128 + signum as i32;
    axlog::warn!(
        "[kernel] pid {} terminated by signal {} (exit_code={})",
        pid, signum, exit_code
    );
    crate::trace_log!(
        "exit_by_signal: pid{} tid{} sig={}",
        pid,
        current_tid(),
        signum
    );

    let pcb = current_pcb();
    #[cfg(has_user_trap)]
    crate::core_dump::fatal_exit(&pcb, signum);
    crate::syscall::robust::cleanup(&pcb);
    clear_child_tid(&pcb);
    process::on_process_exit(pcb, exit_code, signum);

    axtask::exit(exit_code);
}

/// 阶段 8: resolves a copy-on-write store fault for the current process.
///
/// Called from the trap handler for `EXC_STORE_PAGE_FAULT` before the fault is
/// turned into a `SIGSEGV`. Returns `true` when `addr` belonged to a page that
/// `fork()` shared with another address space and now has a private writable
/// copy, i.e. when the faulting store can simply be retried.
pub fn handle_cow_write_fault(addr: usize) -> bool {
    let pcb = current_pcb();
    let guard = pcb.lock();
    let mut aspace = guard.aspace.lock();
    aspace.handle_cow_fault(VirtAddr::from_usize(addr))
}

/// Resolves a user page fault for the current process by lazily populating the
/// faulting page.
///
/// Anonymous `mmap()` regions and the `brk()` heap are mapped *without*
/// physical pages (like Linux does), so the first access to a page takes a
/// fault. `AddrSpace::handle_page_fault` allocates a zeroed frame for it (and
/// also resolves copy-on-write pages), after which the faulting access can be
/// retried. Returns `false` when the address is not backed by a writable /
/// readable area, i.e. when the signal is real.
#[cfg(not(target_arch = "riscv64"))]
pub fn handle_user_page_fault(addr: usize, access: axhal::paging::MappingFlags) -> bool {
    resolve_user_page_fault(addr, access).unwrap_or(false)
}

pub fn resolve_user_page_fault(addr: usize, access: axhal::paging::MappingFlags) -> Result<bool, axmm::FileBusError> {
    let pcb = current_pcb();
    let guard = pcb.lock();
    let mut aspace = guard.aspace.lock();
    aspace.resolve_page_fault(VirtAddr::from_usize(addr), access)
}


pub fn suspend_current_and_run_next() {
    let pid = try_current_pid();
    axtask::yield_now();
    // 阶段 0：被调度回来后打印一次，配合 `switch: ...` 观察调度往返。
    match pid {
        Some(pid) => crate::trace_log!("resume: pid{}", pid),
        None => crate::trace_log!("resume: kernel task"),
    }
}

// ============================================================
// 维度二：作业控制（Stopped）与 ptrace（Traced）的停机/恢复
// ============================================================

/// 这个信号是不是"作业控制停止信号"。
///
/// Linux 的四个：`SIGSTOP`（不可捕获）、`SIGTSTP`（tty 的 Ctrl-Z）、
/// `SIGTTIN`（后台进程读终端）、`SIGTTOU`（后台进程写终端）。
/// 它们走的是**停止**语义，而不是"默认忽略"或"终止"，所以不能进
/// [`check_fatal_signals`] 的终止表，也不能只往 pending 位图里塞一位。
pub fn signal_stops(signum: usize) -> bool {
    matches!(signum, SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU)
}

/// 唤醒 `ppid` 的 `wait4()` 等待队列（停机/继续/退出都要通知父进程）。
fn wake_waiter(ppid: Pid) {
    let queue = process::process_manager().lock().group_wait_queue(ppid);
    if let Some(wq) = queue {
        wq.notify_all(true);
    }
}

/// 维度二：让 `tgid` 整个线程组停下，停机原因记为 `signum`。
///
/// 记账是"每个线程一份"（`model.stop_signal`），因为调度器按线程调度；真正
/// 的挂起发生在每个线程下一次回到 trap 返回路径时
/// （[`stop_self_if_requested`]），这样连"正阻塞在 syscall 里"的线程也会在
/// syscall 返回时停住。
pub fn stop_group(tgid: Pid, signum: usize) {
    let threads = process::process_manager().lock().threads_of(tgid);
    let mut parent = None;
    for (tid, pcb) in &threads {
        let wq = {
            let mut g = pcb.lock();
            if g.state == process::ProcessState::Exited {
                continue;
            }
            g.model.stop_signal = signum;
            g.pending_signals.lock().interrupt_io();
            g.model.stop_reported = false;
            g.state = process::ProcessState::Stopped;
            parent = Some(g.ppid);
            g.wait_queue.clone()
        };
        crate::trace_log!("jobctl: tid{} of group {} stopped by SIG{}", tid, tgid, signum);
        wq.notify_all(true);
    }
    if let Some(ppid) = parent {
        wake_waiter(ppid);
    }
}

/// 维度二：`SIGCONT` —— 恢复 `tgid`，返回被恢复的线程数。
///
/// 恢复时给每个线程记一次 `continue_events`，`wait4(WCONTINUED)` 消费它，
/// 这就是 `WIFCONTINUED` 的来源。
pub fn continue_group(tgid: Pid) -> usize {
    let threads = process::process_manager().lock().threads_of(tgid);
    let mut resumed = 0;
    let mut parent = None;
    for (_, pcb) in &threads {
        let wq = {
            let mut g = pcb.lock();
            if g.state == process::ProcessState::Exited {
                continue;
            }
            {
                let mut pending = g.pending_signals.lock();
                let mut info = g.model.rt_pending.lock();
                for sig in [SIGSTOP, SIGTSTP, SIGTTIN, SIGTTOU] {
                    pending.remove(sig as i32);
                    info.clear(sig as i32);
                }
            }
            let was_stopped = g.model.stop_signal != 0;
            g.model.stop_signal = 0;
            if was_stopped {
                if g.model.ptrace.stop == crate::cred::TraceStop::None {
                    g.model.stop_reported = false;
                    g.state = process::ProcessState::Ready;
                }
                g.model.continue_events += 1;
                resumed += 1;
            }
            parent = Some(g.ppid);
            g.wait_queue.clone()
        };
        wq.notify_all(true);
    }
    if let Some(ppid) = parent {
        wake_waiter(ppid);
    }
    resumed
}

/// 维度二：一个线程组里还有没有"停着"的成员（孤儿停止组判定用）。
pub fn group_has_stopped_member(tgid: Pid) -> bool {
    process::process_manager()
        .lock()
        .threads_of(tgid)
        .iter()
        .any(|(_, pcb)| {
            matches!(
                pcb.lock().state,
                process::ProcessState::Stopped | process::ProcessState::Traced
            )
        })
}


/// 维度二：当前线程在返回用户态之前，检查是否被要求停机。
///
/// 三个来源，优先级从高到低：
///
/// 1. **`SIGKILL`**：即使进程已经停住也必须能死 —— 这是"stop 住的进程收不到
///    `SIGKILL` 会永久卡住"那个 bug 的修复点；
/// 2. **ptrace 停机**（`PTRACE_ATTACH` / 断点 / `PTRACE_SYSCALL`）；
/// 3. **作业控制停机**（`SIGSTOP` 家族）。
///
/// 挂起方式：把 PCB 状态发布成 `Stopped`/`Traced`、唤醒父进程的 `wait4()`，
/// 然后在自己 PCB 的等待队列上以 10 ms 为周期等待。用 `wait_timeout` 而不是
/// 一次性 `wait()`，是因为"谁来唤醒我"取决于另一个进程的 syscall
/// （`SIGCONT`/`PTRACE_CONT`），轮询让这条路径不依赖唤醒顺序也一定收敛。
pub fn stop_self_if_requested() {
    loop {
        let pcb = current_pcb();
        let (job_sig, trace_stop, kill_pending, ppid, wq, default_stop) = {
            let g = pcb.lock();
            let bits = pending_bits(&g);
            let kill = bits & signal_to_bit(SIGKILL) != 0;
            let mut default_stop = None;
            if !g.model.ptrace.observes_signal_delivery() && bits & (signal_to_bit(SIGSTOP) | signal_to_bit(SIGTSTP) | signal_to_bit(SIGTTIN) | signal_to_bit(SIGTTOU)) != 0 {
                let mask = g.signal_mask.lock();
                let actions = g.signal_actions.lock();
                for sig in [SIGSTOP, SIGTSTP, SIGTTIN, SIGTTOU] {
                    if bits & signal_to_bit(sig) != 0 && !mask.contains(sig as i32) && actions[sig - 1].handler == SIG_DFL {
                        take_pending(&g, signal_to_bit(sig));
                        default_stop = Some((g.tgid, sig));
                        break;
                    }
                }
            }
            (g.model.stop_signal, g.model.ptrace.stop, kill, g.ppid, g.wait_queue.clone(), default_stop)
        };

        if kill_pending { exit_current_and_run_next_by_signal(SIGKILL); }
        if trace_stop != crate::cred::TraceStop::None {
            let tracer = pcb.lock().model.ptrace.tracer;
            let alive = tracer.and_then(|tid| process::process_manager().lock().get(tid))
                .is_some_and(|parent| parent.lock().state != process::ProcessState::Exited);
            if !alive {
                pcb.lock().model.ptrace.detach();
                continue;
            }
        }
        if let Some((tgid, sig)) = default_stop {
            if job_sig == 0 { stop_group(tgid, sig); }
            continue;
        }

        if job_sig == 0 && trace_stop == crate::cred::TraceStop::None {
            let mut g = pcb.lock();
            if matches!(
                g.state,
                process::ProcessState::Stopped | process::ProcessState::Traced
            ) {
                g.state = process::ProcessState::Ready;
            }
            return;
        }

        let state = if trace_stop != crate::cred::TraceStop::None {
            process::ProcessState::Traced
        } else {
            process::ProcessState::Stopped
        };
        {
            let mut g = pcb.lock();
            if g.state != state {
                g.state = state;
                crate::trace_log!("jobctl: pid{} parked ({:?}, sig={})", g.pid, state, job_sig);
            }
        }
        wake_waiter(ppid);
        // 10 ms 轮询：不占满 CPU，也不依赖别人精确唤醒。
        wq.wait_timeout(core::time::Duration::from_millis(10));
    }
}

/// 维度二：登记一次 ptrace 停机（`PTRACE_ATTACH`、断点、`PTRACE_SYSCALL`）。
pub fn ptrace_stop(target_tid: Pid, signum: usize) -> bool {
    let Some(pcb) = process::process_manager().lock().get(target_tid) else {
        return false;
    };
    let ppid = {
        let mut g = pcb.lock();
        g.model.ptrace.stop = crate::cred::TraceStop::Signal(signum);
        g.model.ptrace.stop_signal = signum;
        g.model.stop_reported = false;
        g.pending_signals.lock().interrupt_io();
        g.state = process::ProcessState::Traced;
        g.ppid
    };
    wake_waiter(ppid);
    true
}

/// 维度三：给当前线程记一次 CPU 时间。
///
/// 由 trap 路径按"两次 trap 之间的墙钟时间"调用：`user` 为 `true` 表示这段
/// 时间花在用户态（`utime`），否则记 `stime`。单位是 100 Hz 的 tick，
/// 与 `times(2)` / `getrusage(2)` 的口径一致。
pub fn account_cpu_time(user: bool, ticks: u64) {
    if ticks == 0 {
        return;
    }
    let Some(pid) = try_current_pid() else {
        return;
    };
    let pcb = process::process_manager().lock().get(pid);
    if let Some(pcb) = pcb {
        let group = {
            let mut p = pcb.lock();
            if user { p.model.utime_ticks += ticks; } else { p.model.stime_ticks += ticks; }
            p.thread_group.clone()
        };
        let (virtual_due, prof_due) = {
            let mut tg = group.lock();
            if user { tg.cpu_user += ticks; } else { tg.cpu_system += ticks; }
            let delta = core::time::Duration::from_nanos(ticks.saturating_mul(crate::timer::TICK_INTERVAL_NANOS));
            (user && tg.cpu_timers[0].charge(delta), tg.cpu_timers[1].charge(delta))
        };
        // Group selection may lock a PCB. Drop the accounting locks first.
        if virtual_due { crate::timer::signal_group_timer(&group, SIGVTALRM); }
        if prof_due { crate::timer::signal_group_timer(&group, SIGPROF); }
    }
}

/// 维度三：内核态 tick —— **无锁**累加，可在任意持锁点被调用。
///
/// 内核态时钟中断可能发生在某个 syscall 正持有 `PCB`/fd 表锁的时候，因此
/// 这里绝不能去 `process_manager().lock()` 或 `pcb.lock()`（那会立刻触发
/// `axstd::sync::Mutex` 的重入断言："tried to acquire mutex it already owns"）。
/// 计数先挂到当前任务的 `TaskExtImpl::kernel_ticks` 上，等回到
/// [`flush_kernel_ticks`] 再入账。
pub fn note_kernel_tick() {
    let task = axtask::current();
    // SAFETY: `task_ext_ptr()` 只读取任务里的扩展指针，不做任何加锁；为空
    // 说明当前是 idle/内核线程，直接丢弃这次 tick。
    let ptr = unsafe { task.task_ext_ptr() } as *mut crate::TaskExtImpl;
    if ptr.is_null() {
        return;
    }
    // SAFETY: 扩展的内存由任务持有，任务在跑就说明它还活着；`AtomicU64`
    // 的读改写不需要独占访问。
    unsafe {
        (*ptr)
            .kernel_ticks
            .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    }
}

/// 维度三：把该任务累计的内核态 tick 写进 `ProcModel::stime_ticks`。
///
/// 调用点必须在**不持有任何 PCB/fd 锁**的地方（`trap_handler` 返回用户态
/// 之前），这样 `pcb.lock()` 不会重入。
pub fn flush_kernel_ticks() {
    let task = axtask::current();
    let ptr = unsafe { task.task_ext_ptr() } as *mut crate::TaskExtImpl;
    if ptr.is_null() {
        return;
    }
    let ticks = unsafe {
        (*ptr)
            .kernel_ticks
            .swap(0, core::sync::atomic::Ordering::Relaxed)
    };
    if ticks != 0 {
        account_cpu_time(false, ticks);
    }
}

/// Return CPU ticks for a process and the children it has collected with wait.
pub fn group_cpu_times(tgid: Pid) -> (u64, u64, u64, u64) {
    let Some(pcb) = process::process_manager().lock().get(tgid) else { return (0, 0, 0, 0) };
    let process = pcb.lock();
    let group = process.thread_group.lock();
    (group.cpu_user, group.cpu_system, group.child_user, group.child_system)
}

