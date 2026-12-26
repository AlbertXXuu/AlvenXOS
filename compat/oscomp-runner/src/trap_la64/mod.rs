//! Trap handling for LoongArch64 user/kernel mode transitions.
//!
//! This replaces the `panic!("trap_handler not implemented for this
//! architecture")` stub.  The structure mirrors the RISC-V module on purpose:
//! the syscall dispatcher, signal machinery and page-fault resolution are
//! architecture independent and are reused verbatim; only the CSR plumbing and
//! the "return to user mode" step differ.
//!
//! Design notes
//! ------------
//!
//! * The kernel runs in the `0xffff…` window, which DMW2 maps *directly* to
//!   physical memory.  Consequently a page-table switch (`PGDL`) never unmaps
//!   kernel code, so — unlike RISC-V — no trampoline page is needed: the trap
//!   entry and `__restore` run at their normal link address.
//! * `DMW0` identity-maps the *low* half with PLV0 privileges.  The kernel
//!   therefore cannot address a user page through its user virtual address:
//!   that access would be swallowed by DMW0 and hit the wrong physical
//!   address.  The trap-context frame is still stored in the task's
//!   trap-context page (so `task.rs`/`syscall.rs` stay unchanged) but the
//!   assembly reaches it through its **kernel-mapped** address, which
//!   [`trap_return`] recomputes from the page tables on every return.
//! * `KSAVE_KSP` (a kernel scratch CSR) holds that kernel address while the
//!   task runs in user mode, exactly like `sscratch` on RISC-V.

mod context;

use core::arch::{asm, global_asm};

use memory_addr::VirtAddr;

use crate::syscall::{SYS_RT_SIGRETURN, SYS_WAITID, SYS_WAITPID, syscall_dispatch};
use crate::task::{
    check_fatal_signals, current_add_signal, current_trap_cx, current_trap_cx_user_va,
    current_user_token, deliver_signal, exit_current_and_run_next_by_signal,
    suspend_current_and_run_next, SIGBUS, SIGILL, SIGSEGV,
};
use crate::timer::{handle_deadline_interrupt, poll_real_timers};

pub use context::TrapContext;

/// Linux user_pt_regs fields absent from the architecture-neutral trap page.
#[derive(Clone, Copy, Default)]
pub(crate) struct CoreTrap {
    pub orig_a0: usize,
    pub badv: usize,
}

global_asm!(include_str!("trap.S"));

// ---------------------------------------------------------------- CSRs
// `ESTAT` layout: pending interrupt lines in bits 12:0, `ExcCode` in 21:16.
const ESTAT_ECODE_SHIFT: usize = 16;
const ESTAT_ECODE_MASK: usize = 0x3f;
const ESTAT_INT: usize = 0x0;
const ESTAT_IS_TIMER: usize = 1 << 11;

// `ExcCode` values (LoongArch reference manual, "Exception codes").
const ECODE_PIL: usize = 0x1; // page invalid on load
const ECODE_PIS: usize = 0x2; // page invalid on store
const ECODE_PIF: usize = 0x3; // page invalid on fetch
const ECODE_PME: usize = 0x4; // page modification (copy-on-write write)
const ECODE_PPI: usize = 0x7; // privileged page violation
const ECODE_ALE: usize = 0x9; // address alignment error
const ECODE_SYS: usize = 0xb; // syscall
const ECODE_BRK: usize = 0xc; // breakpoint
const ECODE_INE: usize = 0xd; // instruction not implemented
const ECODE_IPE: usize = 0xe; // privileged instruction error
const ECODE_FPE: usize = 0x12; // floating-point exception (not FPU disabled)

// `ECFG` line numbers.
const ECFG_TIMER_LINE: usize = 11;

/// `ESTAT` bits 12:0 are the pending interrupt lines (13 of them).
const ESTAT_INT_MASK: usize = 0x1fff;

/// The only defined bit of `TICLR`: `TI`, write 1 to acknowledge the timer.
const TICLR_TI: usize = 1 << 0;

/// Exception code extracted from `ESTAT[21:16]`.
#[inline]
const fn exception_code(estat: usize) -> usize {
    (estat >> ESTAT_ECODE_SHIFT) & ESTAT_ECODE_MASK
}

/// Whether any interrupt line is pending (`ESTAT[12:0] != 0`).
#[inline]
const fn has_pending_interrupt(estat: usize) -> bool {
    estat & ESTAT_INT_MASK != 0
}

// 编译期不变量（`ESTAT` 的位含义、`ECFG` 行号、`TICLR` 只有 bit0）：
//
// * `ESTAT_IS_TIMER` 与 `ECFG_TIMER_LINE` 出自手册同一张中断线表格，改一个
//   就必须改另一个，否则"使能的线"和"识别的线"错位。
// * `TICLR` **只有 bit0 (`TI`) 有定义**。以前这里写 `1 << 11`（错把 `ESTAT`
//   的行号当成 `TICLR` 的位号），于是定时器中断永远清不掉：`ertn` 之后立刻
//   再陷入，内核态中断风暴，用户态一次都跑不到（QEMU `-d int` 里 40 秒
//   1300 万行 `vector = 11`，`ertn` 到 PLV3 的计数为 0）。
const _: () = {
    assert!(ESTAT_IS_TIMER == 1 << ECFG_TIMER_LINE);
    assert!(TICLR_TI == 1);
    assert!(exception_code(ECODE_SYS << ESTAT_ECODE_SHIFT) == ECODE_SYS);
    assert!(exception_code(0) == 0);
    assert!(has_pending_interrupt(ESTAT_IS_TIMER));
    assert!(!has_pending_interrupt(ECODE_SYS << ESTAT_ECODE_SHIFT));
};

#[inline]
fn read_estat() -> usize {
    let v: usize;
    unsafe { asm!("csrrd {}, 0x5", out(reg) v) };
    v
}

#[inline]
fn read_era() -> usize {
    let v: usize;
    unsafe { asm!("csrrd {}, 0x6", out(reg) v) };
    v
}

#[inline]
fn read_badv() -> usize {
    let v: usize;
    unsafe { asm!("csrrd {}, 0x7", out(reg) v) };
    v
}

/// Writes an exception-entry CSR (`csrwr`, discarding the old value).
///
/// `CSR_EENTRY` and `CSR_TLBRENTRY` are not part of the generic `csrwr`
/// operand set, so each one gets its own `asm!` invocation with a literal
/// immediate.
fn write_csr_entry(csr: usize, value: usize) {
    match csr {
        0xc => unsafe {
            let v = value;
            asm!("csrwr {0}, 0xc", inout(reg) v => _);
        },
        0x88 => unsafe {
            let v = value;
            asm!("csrwr {0}, 0x88", inout(reg) v => _);
        },
        _ => panic!("unsupported entry CSR {:#x}", csr),
    }
}

/// Enables the base floating-point unit (`EUEN.FPE`) for user mode.
///
/// `EUEN.FPE` is zero after reset, and LoongArch raises an `FPD` exception
/// (exception code `0xf`) for *every* floating-point instruction while it is
/// clear.  The kernel itself is built for
/// `loongarch64-unknown-none-softfloat`, so nothing else turns the FPU on and
/// the first FP instruction glibc executes in a test binary (quite early:
/// `printf`/`memcpy` both use it) traps.
///
/// The SIMD bit (`EUEN.SXE`) is deliberately **not** set: `trap.S` saves the
/// 32 architectural FPRs as 64-bit values, which is only a complete context
/// for base floating point.  Enabling LSX would silently drop the upper 64
/// bits of every vector register on a task switch.
fn enable_fpu() {
    let mut euen: usize;
    unsafe { asm!("csrrd {0}, 0x2", out(reg) euen) };
    euen |= 1 << 0; // EUEN.FPE
    unsafe { asm!("csrwr {0}, 0x2", inout(reg) euen => _) };
}

/// Installs the exception and TLB-refill entry points.
///
/// Both must be 4 KiB aligned; `trap.S` guarantees that with `.balign 4096`.
pub fn init() {
    unsafe extern "C" {
        // Distinct from `axcpu`'s symbols: that crate also defines
        // `exception_entry_base`/`handle_tlb_refill`, and both are linked into
        // the image.
        fn oscomp_trap_entry();
        fn oscomp_tlb_refill();
    }
    enable_fpu();
    write_csr_entry(0xc, oscomp_trap_entry as usize);
    write_csr_entry(0x88, oscomp_tlb_refill as usize);
    axlog::info!(
        "LoongArch64 trap entry installed: EENTRY={:#x}, TLBRENTRY={:#x}",
        oscomp_trap_entry as usize,
        oscomp_tlb_refill as usize
    );
}

/// Unmasks the timer interrupt line in `ECFG`.
///
/// `ECFG.VS` is cleared to select fixed (line-based) interrupt mode; the
/// handler decodes the pending line from `ESTAT`.
pub fn enable_timer_interrupt() {
    let mut ecfg: usize;
    unsafe { asm!("csrrd {0}, 0x4", out(reg) ecfg) };
    ecfg &= !(0b111 << 16); // ECFG.VS[18:16] = 0: line-based interrupts
    ecfg |= 1 << ECFG_TIMER_LINE;
    unsafe { asm!("csrwr {0}, 0x4", inout(reg) ecfg => _) };
    // The first deadline is armed by `timer::set_next_trigger()`.
}

/// Acknowledges the timer interrupt.
///
/// LoongArch keeps the timer line asserted until `TICLR` is written.  Only
/// **bit 0 (`TI`)** is defined in that register ("the software clears the
/// timed interrupt signal set by the timer by writing 1 to bit 0"), so the
/// value is `1`, *not* `1 << 11` — bit 11 is the line number in `ESTAT`, and
/// writing it here clears nothing.  A stale pending bit then re-enters the
/// trap right after every `ertn`, which starves user mode completely (the
/// symptom: the guest re-traps every few hundred microseconds on the same
/// user PC and never advances).
#[inline]
pub fn clear_timer_interrupt() {
    let v = TICLR_TI;
    unsafe { asm!("csrwr {0}, 0x44", inout(reg) v => _) };
}

/// Nothing to relocate on LoongArch64.
///
/// The trap entry lives in the kernel text mapped by DMW2 and every task's
/// trap context is an ordinary user page reached through the kernel direct
/// map, so there is no trampoline page to mirror into user address spaces.
#[allow(dead_code)] // kept for API parity with the RISC-V module
pub fn map_trampoline() {}

pub fn map_trampoline_to_user(_aspace: &mut axmm::AddrSpace) {}

/// `sigreturn` 跳板字节码（LoongArch64 版，架构层唯一一份定义）。
///
/// 与 RISC-V 版的唯一区别是指令编码：`addi.d $a7 ($r11), $zero, 139`
/// 后跟 `syscall 0`。LoongArch 的系统调用号在 `$a7`(r11) 里，返回值在
/// `$a0`(r4) 里——与 `trap_handler` 的 `ECODE_SYS` 分支一致。
///
/// `arch_contract` 会强制每个架构都提供这个函数，避免调用点各自抄一份
/// （`execve` 曾经抄的是 RISC-V 字节）。
#[inline]
pub fn sigreturn_trampoline() -> [u8; 8] {
    unsafe extern "C" {
        static oscomp_la64_sigreturn: [u8; 8];
    }
    // The linker symbol denotes the two instructions assembled in trap.S.
    unsafe { oscomp_la64_sigreturn }
}

/// Kernel virtual address of the current task's trap-context frame.
///
/// The frame lives in a user-visible page (so the generic syscall code can
/// read and write it with `AddrSpace::read`/`write`), but the assembly must not
/// use the user virtual address: DMW0 would translate it to the wrong physical
/// address.  Walk the task's own page table and hand back the direct-mapped
/// kernel address of the backing frame instead.
fn trap_frame_kernel_va() -> usize {
    let user_va = current_trap_cx_user_va();
    let pa = {
        let pcb = crate::task::current_pcb();
        let guard = pcb.lock();
        let aspace = guard.aspace.lock();
        aspace
            .query(VirtAddr::from_usize(user_va))
            .unwrap_or_else(|_| panic!("trap context page {:#x} is not mapped", user_va))
            .0
    };
    axhal::mem::phys_to_virt(pa).as_usize()
}

/// Main trap handler, called from assembly.
///
/// On entry the assembly has already saved the user registers into the
/// trap-context page and switched to the kernel stack stored in the frame, so
/// everything below can use `current_trap_cx()` exactly like the RISC-V
/// handler does.  It never returns: it ends in [`trap_return`].
#[unsafe(no_mangle)]
pub fn trap_handler() -> ! {
    let estat = read_estat();
    let ecode = exception_code(estat);
    let badv = read_badv();

    {
        let era = read_era();
        match crate::task::try_current_pid() {
            Some(pid) => crate::trace_log!(
                "trap: pid{} estat={:#x} badv={:#x} era={:#x}",
                pid, estat, badv, era
            ),
            None => crate::trace_log!(
                "trap: <kernel task> estat={:#x} badv={:#x} era={:#x}",
                estat, badv, era
            ),
        }
    }

    // BADV is stale on unrelated traps. Keep only addresses for user access faults.
    // Never read a CSR later in the exit path after a possible context switch.
    if ecode != ECODE_SYS {
        let address = match ecode {
            ECODE_PIL | ECODE_PIS | ECODE_PIF | ECODE_PME | ECODE_PPI | ECODE_ALE => badv,
            _ => 0,
        };
        crate::task::record_core_trap(CoreTrap { orig_a0: 0, badv: address });
    }
    let mut restart_wait = None;
    if ecode == ESTAT_INT && has_pending_interrupt(estat) {
        // ------------------------------------------------------ interrupt
        let external_pending = estat & crate::irq::CPU_PENDING_MASK != 0;
        if external_pending {
            crate::irq::handle_external();
        }
        if estat & ESTAT_IS_TIMER != 0 {
            clear_timer_interrupt();
            if handle_deadline_interrupt() {
                crate::task::account_cpu_time(true, 1);
                suspend_current_and_run_next();
            } else {
                axtask::preempt_if_pending();
            }
        } else if !external_pending {
            panic!("unexpected LoongArch interrupt: ESTAT={:#x}", estat);
        }
    } else {
        // ------------------------------------------------------ exception
        let writeback_needed;
        match ecode {
            ECODE_SYS => {
                let (syscall_pc, sys_num, args) = {
                    let cx = current_trap_cx();
                    let syscall_pc = cx.sepc;
                    cx.sepc += 4; // `syscall` is a 4-byte instruction
                    let sys_num = cx.x[17];
                    let args = [cx.x[10], cx.x[11], cx.x[12], cx.x[13], cx.x[14], cx.x[15]];
                    (syscall_pc, sys_num, args)
                };
                // Save the incoming a0 before the syscall replaces r4 with its return value.
                crate::task::record_core_trap(CoreTrap { orig_a0: args[0], badv: 0 });
                // Let local deadlines wake tasks even when every runnable
                // user task is inside a blocking syscall.
                axhal::asm::enable_irqs();
                let result = syscall_dispatch(sys_num, args);
                axhal::asm::disable_irqs();
                if matches!(sys_num, SYS_WAITPID | SYS_WAITID)
                    && result == -(axerrno::LinuxError::EINTR.code() as isize)
                {
                    restart_wait = Some((syscall_pc, args[0]));
                }

                if sys_num == SYS_RT_SIGRETURN {
                    // The syscall restored the backing frame. Reload the cache
                    // before returning so it does not overwrite that frame.
                    current_trap_cx();
                } else {
                    crate::task::cached_trap_cx_mut().x[10] = result as usize;
                }
                writeback_needed = sys_num != SYS_RT_SIGRETURN;
            }
            _ => {
                writeback_needed = handle_exception(ecode, badv, estat);
            }
        }

        if writeback_needed {
            crate::task::write_current_trap_cx();
        }
    }

    crate::task::flush_kernel_ticks();
    poll_real_timers();

    // Thread-group exit requested by another thread's `exit_group()`.
    if let Some(exit_code) = crate::task::pending_group_exit_code() {
        axlog::warn!(
            "[kernel] tid {} exits: thread group {} was killed by exit_group",
            crate::task::current_pid(),
            crate::task::current_tgid()
        );
        crate::task::exit_current_and_run_next(exit_code);
    }

    // Fatal signals whose default action terminates the process.
    if let Some((signum, _exit_code)) = check_fatal_signals() {
        axlog::warn!(
            "[kernel] Fatal signal {} for pid {}",
            signum,
            crate::task::current_pid()
        );
        exit_current_and_run_next_by_signal(signum);
    }

    crate::task::stop_self_if_requested();

    {
        let cx = current_trap_cx();
        if deliver_signal(cx, restart_wait) {
            crate::task::write_current_trap_cx();
        }
    }

    trap_return();
}

/// Page faults, breakpoints and the other synchronous exceptions.
///
/// Returns `true` when the trap context was modified and has to be written
/// back to the trap-context page before returning to user mode.
fn handle_exception(ecode: usize, badv: usize, estat: usize) -> bool {
    match ecode {
        ECODE_PIS | ECODE_PME => {
            // A store into a page shared copy-on-write by `fork` is not a real
            // fault: give the process a private copy and retry the store.
            if crate::task::handle_cow_write_fault(badv) {
                crate::trace_log!(
                    "cow: pid{} write {:#x} resolved by a private copy",
                    crate::task::current_pid(),
                    badv
                );
            } else if crate::task::handle_user_page_fault(
                badv,
                axhal::paging::MappingFlags::WRITE,
            ) {
                // Lazily populated page (anonymous mmap / brk heap): the
                // mapping is installed now, so returning retries the store.
                crate::trace_log!(
                    "fault: pid{} write {:#x} resolved on demand",
                    crate::task::current_pid(),
                    badv
                );
            } else {
                report_bad_fault(ecode, badv);
                current_add_signal(SIGSEGV);
            }
            false
        }
        ECODE_PIL | ECODE_PIF => {
            let access = if ecode == ECODE_PIF {
                axhal::paging::MappingFlags::EXECUTE
            } else {
                axhal::paging::MappingFlags::READ
            };
            if crate::task::handle_user_page_fault(badv, access) {
                crate::trace_log!(
                    "fault: pid{} access {:#x} resolved on demand",
                    crate::task::current_pid(),
                    badv
                );
            } else {
                report_bad_fault(ecode, badv);
                current_add_signal(SIGSEGV);
            }
            false
        }
        ECODE_PPI => {
            // User code touched a page that is only accessible from PLV0.
            let cx_dbg = current_trap_cx();
            axlog::warn!(
                "Privileged page violation: addr={:#x}, pc={:#x}",
                badv,
                cx_dbg.sepc
            );
            current_add_signal(SIGSEGV);
            false
        }
        ECODE_INE => {
            axlog::warn!(
                "Instruction not implemented at pc={:#x} (ESTAT={:#x})",
                current_trap_cx().sepc,
                estat
            );
            current_add_signal(SIGILL);
            false
        }
        ECODE_IPE => {
            axlog::warn!(
                "Privileged instruction at pc={:#x} (ESTAT={:#x})",
                current_trap_cx().sepc,
                estat
            );
            current_add_signal(SIGILL);
            false
        }
        ECODE_ALE => {
            let pc = current_trap_cx().sepc;
            axlog::warn!("Unaligned access at addr={:#x}, pc={:#x}", badv, pc);
            current_add_signal(SIGBUS);
            false
        }
        ECODE_FPE => {
            current_add_signal(crate::task::SIGFPE);
            false
        }
        ECODE_BRK => {
            // Breakpoint: skip the `break` instruction (4 bytes) and continue.
            current_trap_cx().sepc += 4;
            true
        }
        _ => panic!(
            "Unsupported exception: ecode={}, badv={:#x}, ESTAT={:#x}!",
            ecode, badv, estat
        ),
    }
}

/// Logs a page fault that could not be resolved.
fn report_bad_fault(ecode: usize, badv: usize) {
    let cx_dbg = current_trap_cx();
    axlog::warn!(
        "Page fault: ecode={}, addr={:#x}, pc={:#x}, sp={:#x} ra={:#x} a0={:#x}",
        ecode,
        badv,
        cx_dbg.sepc,
        cx_dbg.x[2],
        cx_dbg.x[1],
        cx_dbg.x[10],
    );
}

/// Return from a trap to user mode.
///
/// Two things must happen before `__restore` takes over:
///
/// 1. the task's kernel stack top, kernel `$tp` and kernel `$r21` are recorded
///    in the frame for the next user trap;
/// 2. the frame is written back to the trap-context page (the generic syscall
///    code and `fork`/`execve` read it through `AddrSpace::read`).
///
/// `__restore` then installs the user page table, restores `ERA`/`PRMD` and
/// `ertn`s back to user mode.
pub fn trap_return() -> ! {
    // `__restore` discards the current Rust frames. Start the next user trap
    // at the task's stack top so repeated traps cannot grow the kernel stack.
    let stack_top = axtask::current()
        .kernel_stack_top()
        .expect("a user task must have a kernel stack");
    let mut regs = [0usize; 2];
    unsafe {
        // The kernel's `$tp` and `$r21` must be restored on the next user trap.
        unsafe extern "C" {
            fn la64_save_kernel_regs(out: *mut usize);
        }
        la64_save_kernel_regs(regs.as_mut_ptr());
    }
    let [tp, r21] = regs;
    {
        let cx = current_trap_cx();
        cx.kernel_sp = stack_top.as_usize();
        cx.kernel_tp = tp;
        cx.kernel_gp = r21;
        // A signal frame lives in writable user memory. PRMD is kernel-owned
        // even when the general registers come from rt_sigreturn.
        cx.sstatus = context::PRMD_USER;
    }
    crate::task::write_current_trap_cx();

    let frame_kva = trap_frame_kernel_va();
    let pgdl = current_user_token();

    unsafe extern "C" {
        fn __restore(frame: usize, pgdl: usize) -> !;
    }
    // Helpers above may reschedule. Arm the returning CPU, never a remote one.
    axhal::asm::disable_irqs();
    crate::timer::set_next_trigger();
    unsafe { __restore(frame_kva, pgdl) }
}

/// Handle traps taken while running in kernel mode.
///
/// Called from `trap.S` with a frame built on the current kernel stack.
/// Kernel-mode ticks keep `axtask::sleep()` expiring while user tasks block.
#[unsafe(no_mangle)]
pub extern "C" fn la64_trap_from_kernel(_cx: *mut TrapContext) {
    let estat = read_estat();
    let ecode = exception_code(estat);

    if ecode == ESTAT_INT && has_pending_interrupt(estat) {
        let external_pending = estat & crate::irq::CPU_PENDING_MASK != 0;
        if external_pending {
            crate::irq::handle_external();
        }
        if estat & ESTAT_IS_TIMER != 0 {
            clear_timer_interrupt();
            if handle_deadline_interrupt() {
                // Kernel IRQs may interrupt code holding a PCB lock.
                crate::task::note_kernel_tick();
            }
            return;
        }
        if external_pending {
            return;
        }
        panic!("unexpected kernel interrupt: ESTAT={:#x}", estat);
    }

    let badv = read_badv();
    let era = read_era();
    panic!(
        "Unsupported exception from kernel: ecode={}, badv={:#x}, era={:#x}, ESTAT={:#x}!",
        ecode, badv, era, estat
    );
}

