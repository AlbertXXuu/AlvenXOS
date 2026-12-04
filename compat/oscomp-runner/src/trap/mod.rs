//! Trap handling for RISC-V user/kernel mode transitions.

mod context;

use core::arch::{asm, global_asm};

use crate::config::TRAMPOLINE;
use crate::syscall::syscall_dispatch;
use crate::task::{
    SIGBUS, SIGFPE, SIGILL, SIGSEGV, SIGTRAP, check_fatal_signals, check_signals_of_current,
    current_add_signal, current_trap_cx, current_trap_cx_user_va, current_user_token,
    deliver_signal, exit_current_and_run_next_by_signal,
};
use crate::timer::handle_deadline_interrupt;

use riscv::register::{scause, sie, sscratch, sstatus, stval, stvec};

global_asm!(include_str!("trap.S"));

/// A user handler can deliberately resume a protection fault many times.
fn handle_memory_fault(code: usize, address: usize, access: axhal::paging::MappingFlags) {
    let signal = match crate::task::resolve_user_page_fault(address, access) {
        Ok(true) => return,
        Ok(false) => SIGSEGV,
        Err(_) => SIGBUS,
    };
    if crate::trace::verbose() || !crate::task::current_catches_signal(signal) {
        let cx = current_trap_cx();
        axlog::warn!(
            "Page fault: code={}, addr={:#x}, pc={:#x}, sp={:#x} ra={:#x} a0={:#x}",
            code, address, cx.sepc, cx.x[2], cx.x[1], cx.x[10],
        );
    }
    current_add_signal(signal);
}

/// `sigreturn` 跳板字节码（架构层唯一一份定义）。
///
/// 装信号处理函数时，内核把这 8 个字节写进 `layout::sigtrampoline()` 页；
/// 用户态处理函数返回时跳到 `layout::sigtrampoline()`，由这段字节发起
/// `rt_sigreturn`(139) 系统调用。
///
/// 这里（连同 `trap_la64` 的同名函数）是**唯一**来源：以前
/// `process.rs` / `test_elf_runner.rs` / `syscall.rs` 的 `execve` 各抄了一份，
/// 而 `execve` 那份写死了 RISC-V 字节 —— 龙芯上任何走 `execve` +
/// 带 `SA_RESTORER` 信号处理函数的程序都会在跳板里执行 RISC-V 指令而 SIGILL。
/// 现在三个调用点都取 `crate::trap::sigreturn_trampoline()`，
/// `arch_contract` 会强制每个架构都提供它。
#[inline]
pub fn sigreturn_trampoline() -> [u8; 8] {
    [
        0x93, 0x08, 0xb0, 0x08, // li a7, 139  (rt_sigreturn)
        0x73, 0x00, 0x00, 0x00, // ecall
    ]
}

/// Map trampoline code into the kernel page table at the TRAMPOLINE address.
///
/// The trap.S code (__alltraps, __restore) is linked at a kernel virtual
/// address but MUST also be accessible at TRAMPOLINE (0x3FFFFFFFFFF000)
/// so that `stvec = TRAMPOLINE` works when the CPU traps from user mode.
///
/// copy_mappings_from() copies the kernel's L2 index 511 PTE to user page
/// tables, but the trampoline code at VPN[1]=511 is NOT mapped even in the
/// kernel page table (kernel lives at VPN[1]=0x1FE-0x1FF). So we must
/// explicitly add a page table entry for TRAMPOLINE.
pub fn map_trampoline() {
    unsafe extern "C" {
        fn __alltraps();
    }
    let trampoline_va = __alltraps as usize;
    let trampoline_page = trampoline_va & !0xfff;
    // Compute physical address: kernel phys = virt - 0xFFFFFFC000000000
    let trampoline_pa = trampoline_page - 0xFFFFFFC000000000;
    axlog::info!(
        "Mapping trampoline: VA={:#x} PA={:#x} -> TRAMPOLINE={:#x}",
        trampoline_page, trampoline_pa, TRAMPOLINE,
    );

    // Map the trampoline code's physical page at TRAMPOLINE in the kernel
    // address space. TRAMPOLINE (0x3FFFFFFFFFF000) is outside the normal
    // Sv39 address space range (top bit must be 1 for kernel), so we use
    // map_linear_override which skips the range check.
    let kernel_aspace = axmm::kernel_aspace();
    let mut kas = kernel_aspace.lock();
    unsafe {
        if kas.map_linear_override(
            memory_addr::VirtAddr::from_usize(TRAMPOLINE),
            memory_addr::PhysAddr::from_usize(trampoline_pa),
            4096,
            axhal::paging::MappingFlags::READ | axhal::paging::MappingFlags::EXECUTE,
        ).is_err() {
            axlog::warn!("Failed to map trampoline at TRAMPOLINE in kernel page table");
        } else {
            axlog::info!("Trampoline mapped at TRAMPOLINE in kernel page table");
        }
    }
    drop(kas);
    unsafe { core::arch::asm!("sfence.vma"); }
}

/// Map trampoline code into a user address space at the TRAMPOLINE address.
///
/// TRAMPOLINE (0x3FFFFFFFFFF000) is outside the user address space range
/// [0, 0x4000000000). We use map_linear_override which bypasses the range
/// check and directly maps into the page table.
pub fn map_trampoline_to_user(aspace: &mut axmm::AddrSpace) {
    unsafe extern "C" {
        fn __alltraps();
    }
    let trampoline_va = __alltraps as usize;
    let trampoline_page = trampoline_va & !0xfff;
    let trampoline_pa = trampoline_page - 0xFFFFFFC000000000;
    axlog::info!(
        "Mapping trampoline to user: VA={:#x} PA={:#x} -> TRAMPOLINE={:#x}",
        trampoline_page, trampoline_pa, TRAMPOLINE,
    );

    // Clear any stale entry left by copy_mappings_from
    let _ = aspace.unmap(memory_addr::VirtAddr::from_usize(TRAMPOLINE), 4096);
    
    // Use map_linear_override to bypass the address range check
    unsafe {
        let result = aspace.map_linear_override(
            memory_addr::VirtAddr::from_usize(TRAMPOLINE),
            memory_addr::PhysAddr::from_usize(trampoline_pa),
            4096,
            // Trap entry and __restore run in S-mode, so this page must
            // NOT have the U bit; S-mode cannot execute a U=1 page.
            axhal::paging::MappingFlags::READ
                | axhal::paging::MappingFlags::EXECUTE
        );
        if result.is_ok() {
            axlog::info!("Trampoline mapped at TRAMPOLINE in user page table");
        } else {
            axlog::warn!("Failed to map trampoline at TRAMPOLINE in user page table: {:?}", result);
        }
    }
}

/// Initialize trap handling.
pub fn init() {
    set_kernel_trap_entry();
}

fn set_kernel_trap_entry() {
    unsafe extern "C" {
        unsafe fn __alltraps();
        unsafe fn __alltraps_k();
    }
    let __alltraps_k_va = __alltraps_k as usize - __alltraps as usize + TRAMPOLINE;
    unsafe {
        core::arch::asm!("csrw stvec, {}", in(reg) __alltraps_k_va);
        sscratch::write(trap_from_kernel as usize);
    }
}

fn set_user_trap_entry() {
    unsafe {
        core::arch::asm!("csrw stvec, {}", in(reg) TRAMPOLINE);
    }
}

pub fn enable_timer_interrupt() {
    unsafe { sie::set_stimer(); }
}

fn enable_supervisor_interrupt() {
    unsafe { sstatus::set_sie(); }
}

fn disable_supervisor_interrupt() {
    unsafe { sstatus::clear_sie(); }
}

// RISC-V scause exception codes
const EXC_USER_ECALL: usize = 8;
const EXC_INST_FETCH_FAULT: usize = 12;
const EXC_LOAD_FAULT: usize = 13;
const EXC_STORE_FAULT: usize = 15;
const EXC_INST_PAGE_FAULT: usize = 1;
const EXC_LOAD_PAGE_FAULT: usize = 5;
const EXC_STORE_PAGE_FAULT: usize = 7;
const EXC_ILLEGAL_INST: usize = 2;
const EXC_BREAKPOINT: usize = 3;

// RISC-V scause interrupt codes
const IRQ_S_TIMER: usize = 5;
const IRQ_S_EXTERNAL: usize = 9;

/// Main trap handler, called from assembly.
#[unsafe(no_mangle)]
pub fn trap_handler() -> ! {
    set_kernel_trap_entry();
    let scause_val: usize;
    unsafe { core::arch::asm!("csrr {}, scause", out(reg) scause_val); }
    let stval_val = stval::read();

    let is_interrupt = (scause_val >> 63) & 1 == 1;
    let code = scause_val & !(1usize << 63);

    // 阶段 0：观测每一次 trap 的来源（pid/scause/stval/sepc）。
    {
        let sepc_val: usize;
        unsafe { core::arch::asm!("csrr {}, sepc", out(reg) sepc_val); }
        match crate::task::try_current_pid() {
            Some(pid) => crate::trace_log!(
                "trap: pid{} scause={:#x} stval={:#x} sepc={:#x}",
                pid,
                scause_val,
                stval_val,
                sepc_val
            ),
            None => crate::trace_log!(
                "trap: <kernel task> scause={:#x} stval={:#x} sepc={:#x}",
                scause_val,
                stval_val,
                sepc_val
            ),
        }
    }

    let mut restart_wait = None;
    if !is_interrupt {
        let mut writeback_needed = false;
        match code {
            EXC_USER_ECALL => {
                let (syscall_pc, sys_num, args) = {
                    let cx = current_trap_cx();
                    let syscall_pc = cx.sepc;
                    cx.sepc += 4;
                    (syscall_pc, cx.x[17], [cx.x[10], cx.x[11], cx.x[12],
                                            cx.x[13], cx.x[14], cx.x[15]])
                };
                enable_supervisor_interrupt();

                // Check if this is sigreturn before dispatching
                let is_sigreturn = sys_num == crate::syscall::SYS_SIGRETURN
                    || sys_num == crate::syscall::SYS_RT_SIGRETURN;

                let result = syscall_dispatch(sys_num, args);
                axtask::check_user_timeslice();
                if matches!(sys_num, crate::syscall::SYS_WAITPID | crate::syscall::SYS_WAITID)
                    && result == -(axerrno::LinuxError::EINTR.code() as isize)
                {
                    restart_wait = Some((syscall_pc, args[0]));
                }

                if is_sigreturn {
                    // The signal return syscall restored the trampoline frame.
                    current_trap_cx();
                } else {
                    crate::task::cached_trap_cx_mut().x[10] = result as usize;
                }
                // CPU accounting and expired alarms can enqueue signals now.
                crate::task::flush_kernel_ticks();
                crate::timer::poll_real_timers();
                if !crate::task::user_return_work_pending() {
                    return_with_cached_frame();
                }
                writeback_needed = true;
            }
            EXC_STORE_FAULT | EXC_STORE_PAGE_FAULT => {
                // 阶段 8: a store into a page that fork() shared copy-on-write
                // is not a real fault. Resolve it by giving this process its
                // own copy; `sepc` is left untouched so the store is retried.
                if crate::task::handle_cow_write_fault(stval_val) {
                    crate::trace_log!(
                        "cow: pid{} write {:#x} resolved by a private copy",
                        crate::task::current_pid(),
                        stval_val
                    );
                } else {
                    handle_memory_fault(code, stval_val, axhal::paging::MappingFlags::WRITE);
                }
            }
            EXC_INST_FETCH_FAULT | EXC_INST_PAGE_FAULT
            | EXC_LOAD_FAULT | EXC_LOAD_PAGE_FAULT => {
                let access = if code == EXC_INST_FETCH_FAULT || code == EXC_INST_PAGE_FAULT {
                    axhal::paging::MappingFlags::EXECUTE
                } else {
                    axhal::paging::MappingFlags::READ
                };
                handle_memory_fault(code, stval_val, access);
            }
            EXC_ILLEGAL_INST => {
                axlog::warn!("Illegal instruction at pc={:#x}", current_trap_cx().sepc);
                current_add_signal(SIGILL);
            }
            EXC_BREAKPOINT => {
                // Keep the breakpoint PC in the saved context for a user handler.
                current_add_signal(SIGTRAP);
            }
            _ => {
                panic!("Unsupported exception: code={}, stval={:#x}!", code, stval_val);
            }
        }

        // Write modified trap context back to user space.
        // __restore reads from the user's trap context page, so modifications
        // to the current task's cached trap context (sepc += 4, x[10] = result,
        // etc.) must be written back or they will be lost, causing infinite
        // ecall loops.
        if writeback_needed {
            crate::task::write_current_trap_cx();
        }
    } else {
        match code {
            IRQ_S_TIMER => {
                // Alarm interrupts wake sleepers without charging a scheduler tick.
                if handle_deadline_interrupt() {
                    crate::task::account_cpu_time(true, 1);
                }
                axtask::preempt_if_pending();
            }
            IRQ_S_EXTERNAL => {
                crate::board::irq_handler();
            }
            _ => {
                panic!("Unsupported interrupt: code={}, stval={:#x}!", code, stval_val);
            }
        }
    }

    // 阶段 5：`exit_group()` 已经判了整个线程组死刑：组内每个线程都必须退出
    // 用户态（Linux 用一个内部 SIGKILL 达到同样效果）。线程可能正在用户态运行，
    // 只有回到 trap handler 才有机会检查；因此这里在返回用户态之前截住它。
    if let Some(exit_code) = crate::task::pending_group_exit_code() {
        axlog::warn!(
            "[kernel] tid {} exits: thread group {} was killed by exit_group",
            crate::task::current_pid(),
            crate::task::current_tgid()
        );
        crate::task::exit_current_and_run_next(exit_code);
    }

    crate::timer::poll_real_timers();

    if let Some(caught) = crate::task::deliver_traced_signal(restart_wait) {
        if caught { crate::task::write_current_trap_cx(); }
        trap_return();
    }

    // Check for fatal signals (default action = terminate, no handler)
    if let Some((signum, _exit_code)) = check_fatal_signals() {
        // Records `exit_signal` on the PCB so the parent's `wait4()` reports
        // `WIFSIGNALED(status)` / `WTERMSIG(status) == signum`.
        exit_current_and_run_next_by_signal(signum);
    }

    // Charge syscall time here, after releasing PCB/fd locks.
    crate::task::flush_kernel_ticks();
    crate::task::stop_self_if_requested();

    // Try to deliver any pending signals with user handlers
    {
        let mut cx = current_trap_cx();
        if deliver_signal(&mut cx, restart_wait) {
            crate::task::write_current_trap_cx();
        }
    }

    trap_return();
}

/// Return from trap to user mode.
///
/// Each user trap starts at the task's kernel stack top. The trampoline
/// discards the current Rust frames when it jumps back to user mode.
#[unsafe(no_mangle)]
pub fn trap_return() -> ! {
    disable_supervisor_interrupt();
    current_trap_cx();
    return_with_cached_frame();
}

/// Publish the completed frame once, immediately before restoring userspace.
fn return_with_cached_frame() -> ! {
    disable_supervisor_interrupt();

    let stack_top = axtask::current()
        .kernel_stack_top()
        .expect("a user task must have a kernel stack");
    let current_tp: usize;
    let current_gp: usize;
    unsafe {
        asm!("mv {}, tp", out(reg) current_tp);
        asm!("mv {}, gp", out(reg) current_gp);
    }
    {
        let cx = crate::task::cached_trap_cx_mut();
        // 诊断：sret 只会把 sstatus.SPIE 搬进 SIE，SPIE=0 意味着回到用户态后
        // 中断被永久关闭，系统会"静默卡住"（没有 tick、没有抢占）。
        if !cx.sstatus.spie() {
            axlog::warn!(
                "[dbg] trap_return: tid={} SPIE=0 sepc={:#x} sp={:#x} sstatus={:?}",
                crate::task::current_pid(),
                cx.sepc,
                cx.x[2],
                cx.sstatus
            );
        }
        cx.kernel_sp = stack_top.as_usize();
        cx.kernel_tp = current_tp;
        cx.kernel_gp = current_gp;
    }
    crate::task::write_current_trap_cx();

    let trap_cx_user_va = current_trap_cx_user_va();
    let user_satp = current_user_token();
    unsafe extern "C" {
        unsafe fn __alltraps();
        unsafe fn __restore();
    }
    let restore_va = __restore as usize - __alltraps as usize + TRAMPOLINE;
    // The context helpers above can reschedule. Commit the vector only after
    // releasing their guards, when no other task can replace it before sret.
    disable_supervisor_interrupt();
    set_user_trap_entry();
    unsafe {
        asm!(
            "fence.i",
            "jr {restore_va}",
            restore_va = in(reg) restore_va,
            in("a0") trap_cx_user_va,
            in("a1") user_satp,
            options(noreturn)
        );
    }
}

/// Handle traps from kernel mode.
#[unsafe(no_mangle)]
pub fn trap_from_kernel(_trap_cx: &TrapContext) {
    let scause_val: usize;
    unsafe { core::arch::asm!("csrr {}, scause", out(reg) scause_val); }
    let stval_val = stval::read();
    let is_interrupt = (scause_val >> 63) & 1 == 1;
    let code = scause_val & !(1usize << 63);

    if is_interrupt {
        match code {
            IRQ_S_EXTERNAL => { crate::board::irq_handler(); }
            IRQ_S_TIMER => {
                if handle_deadline_interrupt() {
                    crate::task::note_kernel_tick();
                }
            }
            _ => { panic!("Unsupported IRQ from kernel: code={}", code); }
        }
    } else {
        let sepc_val: usize;
        unsafe { core::arch::asm!("csrr {}, sepc", out(reg) sepc_val); }
        // Diagnostic: without a debugger the only way to tell *who* raised the
        // kernel-mode exception is to look at the return addresses left on the
        // kernel stack. Only values that fall into the kernel text range are
        // printed (everything else is stack garbage or user data).
        let sp_val: usize;
        unsafe { core::arch::asm!("mv {}, sp", out(reg) sp_val); }
        axlog::error!("kernel exception: sp={:#x}", sp_val);
        let mut i = 0;
        while i < 128 {
            let v = unsafe { *((sp_val + i * 8) as *const usize) };
            if (0xffffffc0_8080_0000..0xffffffc0_8100_0000).contains(&v) {
                axlog::error!("  stack[{:3}] = {:#x}", i, v);
            }
            i += 1;
        }
        panic!(
            "Unsupported exception from kernel: code={}, stval={:#x}, sepc={:#x}!",
            code, stval_val, sepc_val
        );
    }
}

pub use context::TrapContext;
