
//! Stub trap module for architectures without a real trap implementation.
//!
//! Only `riscv64` (`src/trap/`) and `loongarch64` (`src/trap_la64/`) have real
//! trap entry code; this module keeps the crate compiling elsewhere and makes
//! the missing functionality fail loudly at run time instead of silently
//! misbehaving.

#[repr(C)]
#[derive(Debug)]
pub struct TrapContext {
    pub x: [usize; 32],
    pub sstatus: usize,
    pub sepc: usize,
    pub kernel_satp: usize,
    pub kernel_sp: usize,
    pub trap_handler: usize,
}

impl TrapContext {
    /// A zero-filled trap context (see the RISC-V version for details).
    pub fn zeroed() -> Self {
        // SAFETY: all fields are integers; all-zero is a valid value.
        unsafe { core::mem::zeroed() }
    }

    pub fn set_sp(&mut self, sp: usize) {
        self.x[2] = sp;
    }

    pub fn app_init_context(
        entry: usize,
        sp: usize,
        kernel_satp: usize,
        kernel_sp: usize,
        trap_handler: usize,
    ) -> Self {
        Self {
            x: [0; 32],
            sstatus: 0,
            sepc: entry,
            kernel_satp,
            kernel_sp,
            trap_handler,
        }
    }
}

pub fn init() {}

pub fn enable_timer_interrupt() {}

pub fn trap_handler() -> ! {
    panic!("trap_handler not implemented for this architecture");
}

pub fn trap_return() -> ! {
    panic!("trap_return not implemented for this architecture");
}

pub fn trap_from_kernel(_trap_cx: &TrapContext) {}

pub fn map_trampoline() {}

pub fn map_trampoline_to_user(_aspace: &mut axmm::AddrSpace) {}

/// 没有架构能提供真实跳板时给全零：`execve`/`signal` 会把它写进跳板页，
/// 真被执行时是非法指令，比"看起来能用"更容易定位。
pub fn sigreturn_trampoline() -> [u8; 8] {
    [0; 8]
}
