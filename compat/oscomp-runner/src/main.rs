#![no_std]
#![no_main]
#![feature(linkage)]

extern crate alloc;

#[macro_use]
extern crate axstd;

// ============================================================
// Module declarations
// ============================================================

mod config;
mod ext2;
mod ext4_vfs;
mod myfs;
mod trace;

// ============================================================
// 架构层（arch layer）
// ============================================================
//
// 这里的 `cfg` 只写两种东西：
//
//  * **能力**（`has_user_trap` / `has_external_irq`）——由 `build.rs` 按
//    `target_arch` 发出，表达"这个架构提供什么"。架构无关的代码（`fork`、
//    `execve`、`read(0,..)`）一律只认能力，不再枚举架构名，见
//    `docs/dual-arch.md`。
//  * **身份**（`target_arch = "..."`）——"这块汇编/这组 CSR 属于谁"，
//    只出现在架构层内部。
#[cfg(target_arch = "riscv64")]
mod board;
#[cfg(has_user_trap)]
mod core_dump;
#[cfg(target_arch = "riscv64")]
mod sbi;
#[cfg(target_arch = "riscv64")]
mod plic;
#[cfg(target_arch = "riscv64")]
mod irq;
#[cfg(target_arch = "loongarch64")]
#[path = "irq_la.rs"]
mod irq;
#[cfg(has_external_irq)]
mod uart_rx;

// 定时器 + 用户态陷入层：只有提供用户态陷入实现的架构才需要。
#[cfg(has_user_trap)]
mod timer;

// RISC-V：`src/trap/`（trampoline 页 + `sret`）。
#[cfg(target_arch = "riscv64")]
mod trap;

// LoongArch64：`src/trap_la64/`（DMW2 直映、无 trampoline、`ertn` 返回）。
#[cfg(target_arch = "loongarch64")]
#[path = "trap_la64/mod.rs"]
mod trap;

// 其它架构：空实现 + 运行时显式 panic，保证仍能编译。
#[cfg(not(has_user_trap))]
#[path = "trap_stub.rs"]
mod trap;

// 双架构"契约"：把上面这些模块必须提供的 API 固定成一条 trait，
// 任一架构漏实现 / 改签名都在**编译期**报错（见该文件的说明）。
#[cfg(has_user_trap)]
mod arch_contract;

// Multi-process support modules
mod process;
mod record_locks;
mod file_leases;
mod sysv_msg;
mod sysv_sem;
mod ipc;
mod sysv_shm;
mod elf_loader;
mod syscall;
// Filesystem, network and task support modules.
mod epoll;
mod memfs;
mod shared_file_maps;
mod net;
mod unix_dgram;
mod task;
#[cfg(target_arch = "riscv64")]
mod rv64_signal;

// User-pointer validation + bounded copies (`EFAULT`/`EINVAL` instead of a
// kernel panic on a bogus `ptr + len`).
mod uaccess;
mod vfat;
// 阶段 8：设备层 —— 设备注册表、字符/块设备节点、中断注册与 `/proc` 视图。
mod drivers;
// 维度一/二/三/六：凭证、rlimit、会话/控制终端、实时信号队列、ptrace 状态。
// 纯数据结构，挂在 `ProcessControlBlock::model` 上。
mod cred;
// 阶段 8: synthetic /proc (`/proc/self/{exe,cmdline,comm,stat,status}`).
mod procfs;

// Real test runner that loads ELF from ext4 and executes them
mod test_runner;

// ELF test runner - loads and executes individual ELF binaries
mod test_elf_runner;

// ============================================================
// Task extension: bind PID to each kernel task
// ============================================================

use axtask::def_task_ext;
use memory_addr::VirtAddr;

use crate::process::Pid;
use crate::trap::TrapContext;

/// Task extension data that associates each kernel task with a process.
pub struct TaskExtImpl {
    /// The PID of the PCB bound to this task.
    ///
    /// 阶段 5：PCB 是按线程分配的，所以这里就是该线程自己的 TID（`tid`）。
    /// 进程号（线程组 ID）在 PCB 的 `tgid` 字段上，用
    /// `crate::task::current_tgid()` 取。
    pub pid: Pid,
    /// The TID of this kernel task (equals `pid`: one PCB per task/thread).
    pub tid: Pid,
    /// Whether this task runs in user mode.
    pub is_user: bool,
    /// User-space virtual address of this task's trap-context page.
    ///
    /// Threads of one process share the address space but each has its own
    /// trap-context page, so this address belongs to the task, not to the PCB.
    pub trap_ctx_vaddr: VirtAddr,
    /// Cached copy of this task's trap context.
    ///
    /// Filled from the user page when the task enters the trap handler, used
    /// as the working copy while the trap is handled (which may block and
    /// switch to other tasks), and written back before returning to user mode.
    /// Being per-task is what keeps one process's syscall from clobbering
    /// another's saved registers.
    pub trap_cx: TrapContext,
    // User trap metadata stays in the task, outside the 72-slot assembly/signal frame.
    #[cfg(target_arch = "loongarch64")]
    core_trap: trap::CoreTrap,
    /// 维度三：内核态 tick 计数（`stime` 的原料）。
    ///
    /// 内核态时钟中断可能落在**任意持锁点**上（比如某个 syscall 正持有
    /// `PCB` 或 fd 表的锁），所以这里只能用无锁的原子计数累加；真正的
    /// 记账（把计数加到 `ProcModel::stime_ticks`）放在返回用户态之前，
    /// 那时手上的锁都已经释放了。见 [`crate::task::note_kernel_tick`] /
    /// [`crate::task::flush_kernel_ticks`]。
    pub kernel_ticks: core::sync::atomic::AtomicU64,
}

impl TaskExtImpl {
    /// Creates the task extension for a single-task process (`tid == pid`).
    ///
    /// The trap-context page is assumed to live at the default location; use
    /// [`crate::task::set_current_trap_ctx_vaddr`] for per-thread pages.
    pub fn new(pid: Pid, is_user: bool) -> Self {
        Self {
            pid,
            tid: pid,
            is_user,
            trap_ctx_vaddr: crate::process::layout::trap_context_base(),
            trap_cx: TrapContext::zeroed(),
            #[cfg(target_arch = "loongarch64")]
            core_trap: trap::CoreTrap::default(),
            kernel_ticks: core::sync::atomic::AtomicU64::new(0),
        }
    }
}

def_task_ext!(TaskExtImpl);

// ============================================================
// AxNamespace interface implementation
// ============================================================

struct AxNamespaceImpl;

#[crate_interface::impl_interface]
impl axns::AxNamespaceIf for AxNamespaceImpl {
    fn current_namespace_base() -> *mut u8 {
        // Use global namespace for now
        axns::AxNamespace::global().base()
    }
}

// ============================================================
// Shutdown helpers
// ============================================================

// RISC-V shutdown
#[cfg(target_arch = "riscv64")]
use sbi_rt::{system_reset, Shutdown, NoReason};

// LoongArch shutdown
#[cfg(target_arch = "loongarch64")]
use axhal::power::system_off;

// ============================================================
// Main entry point
// ============================================================

#[unsafe(no_mangle)]
fn main() {
    println!("==== oscomp-runner start ====");

    // LoongArch64: keep the per-trap trace off by default.
    //
    // Recording every trap prints ~3 lines to the 16550 UART, and one line of
    // output already costs more than the 10 ms tick period on this platform.
    // With tracing on, the trap handler spends the whole tick writing to the
    // console and user mode never gets to run (the guest clock barely
    // advances).  The switch is still there: `trace::set_verbose(true)`.
    #[cfg(target_arch = "loongarch64")]
    crate::trace::set_verbose(false);

    // Initialize the process manager
    crate::process::process_manager();

    // 阶段 0：注册任务切换钩子（打印 `from_pid -> to_pid`）
    axtask::set_task_switch_hook(Some(crate::task::log_task_switch));
    println!(
        "[TRACE] verbose tracing = {} (switch it in compat/oscomp-runner/src/trace.rs)",
        crate::trace::verbose()
    );

    // Initialize trap handling
    #[cfg(has_user_trap)]
    {
        println!("Initializing trap handling...");
        // RISC-V: map the trampoline code into the kernel page table at
        // TRAMPOLINE (a no-op on LoongArch64, where the trap entry is reachable
        // through DMW2).
        #[cfg(target_arch = "riscv64")]
        crate::trap::map_trampoline();
        // Install the trap entry point (stvec / EENTRY).
        crate::trap::init();
        // Route UART0 receive interrupts after installing the trap entry.
        #[cfg(has_external_irq)]
        crate::irq::init();
        println!("Trap handling initialized.");
    }

    // Enable timer before running tests
    #[cfg(has_user_trap)]
    {
        crate::trap::enable_timer_interrupt();
        crate::timer::set_next_trigger();
    }

    // 阶段 8：登记设备。ArceOS runtime 已经把硬件探测/驱动初始化做完
    // （`axdriver::init_drivers` → `axfs::init_filesystems` / `axnet::init_network`），
    // 这里把它们翻译成用户态可见的设备节点（`/dev/*`）与 `/proc` 视图。
    crate::drivers::init();
    for record in crate::drivers::devices() {
        println!("[dev] {}", crate::drivers::describe(&record));
    }

    // 阶段 4：先创建 init（PID 1），再跑测试。
    //
    // init 是一个内核常驻的 PCB（不挂任务）：它不运行用户程序，但它是所有
    // 测试进程的父进程，也是孤儿进程的收养者 / 回收者。这样 `pid=1` 才真正
    // 是 init 而不是"第一个测试进程"，并且父进程先死时子进程仍然有一个活着的
    // 父进程可以回收它（见 process::on_process_exit）。
    //
    // 必须在任何 alloc_pid() 之前调用，否则 PID 1 会被第一个测试进程占掉。
    match crate::process::ensure_init_process() {
        Ok(init) => {
            let p = init.lock();
            println!(
                "[init] PID {} ready: ppid={}, exe={}, reaper of orphans",
                p.pid,
                p.ppid,
                &*p.exe_path.lock()
            );
        }
        Err(e) => println!("[init] WARNING: cannot create init: {:?}", e),
    }

    // Run all test suites automatically
    println!("==================================================");
    println!("Starting automatic test suite execution...");
    println!("==================================================");
    
    println!("Filesystem loaded successfully.");
    
    // The root filesystem is mounted by axfs during runtime initialization.
    // It uses the read-only ext4_view adapter in `myfs.rs`.
    println!("Filesystem ready (ext4 read-only via ext4_view).");

    #[cfg(target_arch = "riscv64")]
    {
        crate::memfs::install_musl_loaders();
        crate::memfs::install_glibc_runtime_links();
        crate::memfs::install_glibc_locale();
    }
    #[cfg(rv64_glibc_unwinder)]
    crate::memfs::install_glibc_unwinder();

    let finished = crate::test_runner::run_all_tests();

    // 阶段 4：所有测试跑完后做最后一次回收，确认进程表里只剩 init。
    // 阶段 5：再加一次"游离线程"清理 —— 线程正常会自回收，这里兜住那些
    // leader 已被父进程回收、自己又晚一步退出的线程。
    let (reaped, left) = {
        let mut pm = crate::process::process_manager().lock();
        let n = pm.reap_zombie_children_of(crate::process::INIT_PID)
            + pm.reap_orphan_zombies()
            + pm.reap_zombie_threads();
        (n, pm.count())
    };
    println!(
        "[reaper] final sweep: reaped {} zombie(s); {} pcb(s) left in table (init included)",
        reaped, left
    );
    
    println!("==================================================");
    if finished && left == 1 {
        println!("All test suites completed!");
    } else {
        println!("Test run incomplete. Check the suite and process cleanup results.");
    }
    println!("==================================================");

    // RISC-V shutdown
    #[cfg(target_arch = "riscv64")]
    system_reset(Shutdown, NoReason);

    // LoongArch: call system_off for fast shutdown
    #[cfg(target_arch = "loongarch64")]
    system_off();

    println!("==== oscomp-runner end ====");
}
