//! 双架构"契约"：把架构层必须提供的 API 固定成一条 trait，并钉死
//! 跨架构共享的编译期不变量。
//!
//! 为什么需要这个文件
//! ------------------
//! 内核里 `task.rs` / `syscall.rs` / `process.rs` / `test_elf_runner.rs` 都是
//! 架构无关的：它们直接调 `crate::trap::trap_return()`、
//! `TrapContext::app_init_context(..)` 等等。以前两个 trap 模块靠"人肉保持一致"，
//! 漏一处只有在**运行时**才会暴露，而且症状往往偏离原因很远。两个真实例子：
//!
//! * `fork()` 里子进程入口的 `crate::trap::trap_return()` 曾被
//!   `#[cfg(target_arch = "riscv64")]` 挡住，龙芯上 fork 的子进程直接走
//!   fallback 分支退出（`fork` 用例全挂，日志却只有一行 "not implemented"）。
//! * `execve` 里写死了 RISC-V 的 `sigreturn` 跳板字节，龙芯上任何
//!   `execve` + 信号处理函数的程序都会在跳板里 SIGILL。
//!
//! 这两类问题在编译期就能抓住：只要把"架构层必须提供什么"写成一条 trait，
//! 并给当前架构写一个**只做转发**的 impl，那么任何漏实现或签名漂移都会变成
//! 编译错误。
//!
//! 这里还有一组 `const _: () = assert!(..)` 编译期断言，钉住
//! [`TRAP_CONTEXT_SLOTS`] 这个跨架构 ABI：`trap.S` 的偏移、`TrapContext`
//! 的字段顺序、以及"架构无关代码把陷阱上下文当成 72 槽不透明记录"这个前提
//! 三者必须同时成立。改动任何一个都会立刻编译失败，而不是等某个用例跑崩。

use axmm::AddrSpace;

use crate::trap::TrapContext;

/// 陷阱上下文槽数（每槽 8 字节）：`x[0..32]` + `sstatus`/`sepc` + 6 个记录
/// 字段 + `fp[0..32]` + `fcsr` = `32 + 2 + 5 + 32 + 1 = 72`。
///
/// 两个架构的 `trap.S` 都按"槽号 × 8"取址（见各 `context.rs` 的布局表），
/// 所以这个数字是**汇编与 Rust 之间的 ABI**，不能只改一边。
#[allow(dead_code)] // 只在上面的编译期断言里用
pub const TRAP_CONTEXT_SLOTS: usize = 72;

// 共享 ABI 的编译期断言。
const _: () = {
    assert!(
        core::mem::size_of::<TrapContext>() == TRAP_CONTEXT_SLOTS * 8,
        "TrapContext 必须是 72 个 8 字节槽：改字段等于改 trap.S 的偏移量"
    );
    assert!(
        core::mem::align_of::<TrapContext>() == 8,
        "TrapContext 必须 8 字节对齐，trap.S 按 8 字节槽取址"
    );
};

// 能力之间的一致性：外部中断控制器依附于用户态陷入实现
// （`ECFG`/`sie` 是同一套 CSR 家族），反过来不成立。
const _: () = {
    assert!(
        !cfg!(has_external_irq) || cfg!(has_user_trap),
        "has_external_irq 蕴含 has_user_trap"
    );
};

/// 架构层契约。
///
/// **不要**在架构无关的代码里通过这个 trait 调用（那边直接用
/// `crate::trap::*`）：它是一层编译期检查，不是运行时抽象。新增一个架构时，
/// 只要 `impl UserTrapArch for Active` 能编译通过，就说明它把架构无关代码
/// 需要的接口都提供齐了。
#[allow(dead_code)] // 只用于编译期检查，没有运行期调用点
pub trait UserTrapArch {
    /// 安装陷入入口（`stvec` / `EENTRY`）以及架构私有的运行时准备
    /// （如在龙芯上打开 `EUEN.FPE`）。
    fn init();

    /// 使能时钟中断线。
    fn enable_timer_interrupt();

    /// 把陷入入口镜像到用户地址空间（RISC-V 的 trampoline 页；龙芯上是空操作）。
    fn map_trampoline();

    /// 为新地址空间准备陷入入口（建 aspace 时调用，与 [`Self::map_trampoline`]
    /// 分开是因为 kernel 与 user 页表各要一次）。
    fn map_trampoline_to_user(aspace: &mut AddrSpace);

    /// `sigreturn` 跳板字节码。
    ///
    /// 必须是**架构唯一**来源：`signal` 安装处理函数、`execve` 重建地址空间
    /// 都从这里取，避免各调用点各抄一份（历史上抄错过）。
    fn sigreturn_trampoline() -> [u8; 8];

    /// 陷入处理主函数（架构无关逻辑都在里面，但入口由各架构装配）。
    fn trap_handler() -> !;

    /// 返回用户态。
    ///
    /// `fork` / `clone` 出来的新任务就是从这里"启动"的：任务函数体直接调用
    /// 它，由它恢复用户寄存器并 `sret` / `ertn`。
    fn trap_return() -> !;

    /// 全零陷阱上下文（每个任务的工作副本初值）。
    fn context_zeroed() -> TrapContext;

    /// 设置上下文里的用户栈指针（`x[2]`）。
    fn context_set_sp(cx: &mut TrapContext, sp: usize);

    /// 构造一个"即将进入用户态"的陷阱上下文。
    ///
    /// `kernel_satp` 在 RISC-V 上会被编码进 `satp`（Sv39 mode + PPN），
    /// 在龙芯上被忽略（DMW2 直映，不需要切页表）。
    fn app_init_context(
        entry: usize,
        sp: usize,
        kernel_satp: usize,
        kernel_sp: usize,
        trap_handler: usize,
    ) -> TrapContext;
}

/// 当前架构的标记类型：契约的 impl 目标。
#[allow(dead_code)]
pub struct Active;

#[allow(dead_code)]
impl UserTrapArch for Active {
    fn init() {
        crate::trap::init()
    }

    fn enable_timer_interrupt() {
        crate::trap::enable_timer_interrupt()
    }

    fn map_trampoline() {
        crate::trap::map_trampoline()
    }

    fn map_trampoline_to_user(aspace: &mut AddrSpace) {
        crate::trap::map_trampoline_to_user(aspace)
    }

    fn sigreturn_trampoline() -> [u8; 8] {
        crate::trap::sigreturn_trampoline()
    }

    fn trap_handler() -> ! {
        crate::trap::trap_handler()
    }

    fn trap_return() -> ! {
        crate::trap::trap_return()
    }

    fn context_zeroed() -> TrapContext {
        TrapContext::zeroed()
    }

    fn context_set_sp(cx: &mut TrapContext, sp: usize) {
        cx.set_sp(sp)
    }

    fn app_init_context(
        entry: usize,
        sp: usize,
        kernel_satp: usize,
        kernel_sp: usize,
        trap_handler: usize,
    ) -> TrapContext {
        TrapContext::app_init_context(entry, sp, kernel_satp, kernel_sp, trap_handler)
    }
}
