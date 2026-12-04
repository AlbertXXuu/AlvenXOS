//! Saved register state of one user task on LoongArch64.
//!
//! The field layout is **identical** to the RISC-V `TrapContext`: the rest of
//! the kernel (`task.rs`, `process.rs`, `syscall.rs`, the signal code) treats
//! a trap context as an opaque 72-slot record and only ever touches `x[..]`,
//! `sepc` and the bookkeeping fields.  Keeping one ABI for both architectures
//! is what lets those modules stay architecture-independent.
//!
//! The *slot numbers* therefore follow the RISC-V ABI — `x[1] = ra`,
//! `x[2] = sp`, `x[10..17] = a0..a7` — and `trap.S` holds the mapping table
//! that spills LoongArch GPRs onto them:
//!
//! | LoongArch | RISC-V slot | | LoongArch | RISC-V slot |
//! |-----------|-------------|-|-----------|-------------|
//! | `$ra`  (r1)  | `x[1]`  | | `$a0..$a7` (r4..r11) | `x[10..17]` |
//! | `$sp`  (r3)  | `x[2]`  | | `$t0` (r12) | `x[3]` |
//! | `$tp`  (r2)  | `x[4]`  | | `$t1..$t5` (r13..r17) | `x[5..9]` |
//! | `$t6..$t8` (r18..r20) | `x[18..20]` | | `$r21` | `x[21]` |
//! | `$fp`  (r22) | `x[22]` | | `$s0..$s8` (r23..r31) | `x[23..31]` |
//!
//! `sstatus` holds `PRMD` on this architecture and `sepc` holds `ERA`, so the
//! generic code that reads `cx.sepc` to report a program counter, or writes
//! `cx.x[10]` to return a value, keeps working unchanged.

/// `PRMD` value that makes `ertn` drop back to user mode (PLV3) with
/// interrupts enabled.
///
/// `ertn` loads `CRMD.PLV` from `PRMD.PPLV` and `CRMD.IE` from `PRMD.PIE`:
/// `PPLV` is bits 1:0 and `PIE` is bit 2 in LoongArch's `PRMD` (not the
/// RISC-V `sstatus` bit positions), so the entry context must carry
/// `PPLV = 3` and `PIE = 1`.
pub(super) const PRMD_USER: usize = 3 | (1 << 2);

/// Saved register state of one user task at a trap boundary.
///
/// The layout is shared with `trap.S`: the assembly saves/restores at the
/// fixed byte offsets written below (field index * 8), so **reordering the
/// fields here means editing `trap.S` as well**.
#[repr(C)]
#[derive(Debug)]
pub struct TrapContext {
    /// `x[0..32]`: LoongArch GPRs mapped onto RISC-V slot numbers (see the
    /// module documentation).  `x[0]` is the hard-wired zero register.
    pub x: [usize; 32],
    /// Saved `PRMD` (index 32) — the register `ertn` restores `CRMD` from.
    pub sstatus: usize,
    /// Saved `ERA` (index 33), i.e. the user program counter.
    pub sepc: usize,
    /// Root of the kernel page table (index 34).
    ///
    /// Unused on LoongArch64: the kernel lives in the `0xffff…` window that
    /// DMW2 maps directly to physical memory, so `ertn` does not need a page
    /// table switch to reach kernel code.  The field is kept so that the
    /// structure stays identical to the RISC-V one.
    pub kernel_satp: usize,
    /// Kernel stack top of this task (index 35).
    pub kernel_sp: usize,
    /// Address of `trap_handler()` (index 36).
    pub trap_handler: usize,
    /// Kernel thread pointer saved on user entry (index 37).  User code
    /// (glibc TLS) owns `$tp`, so the trampoline must restore the kernel one
    /// before entering Rust trap handling.
    pub kernel_tp: usize,
    /// Kernel `$r21` (index 38, the RISC-V layout calls this `kernel_gp`).
    ///
    /// LoongArch has no global pointer; ArceOS keeps the per-CPU base in
    /// `$r21` instead, and user code is free to clobber it.
    pub kernel_gp: usize,
    /// `f[0..32]`: the 32 floating-point registers (index 39..70).
    ///
    /// `trap.S` only touches them when `EUEN.FPE` is set: executing `fst.d`
    /// with the FPU disabled raises an `FPD` (floating-point disabled)
    /// exception.
    pub fp: [u64; 32],
    /// `FCSR` in bits 31:0 and the eight FP condition flags in bits 39:32 (index 71).
    pub fcsr: usize,
}

impl TrapContext {
    /// A zero-filled trap context.
    ///
    /// Used as the per-task cache before the first trap fills it from the
    /// user-space trap-context page. All fields are integers / bitfields, so
    /// an all-zero value is a valid value (it is never executed directly).
    pub fn zeroed() -> Self {
        // SAFETY: `TrapContext` is `#[repr(C)]` and made up exclusively of
        // integer and integer-wrapper fields, for which all-zero is valid.
        unsafe { core::mem::zeroed() }
    }

    pub fn set_sp(&mut self, sp: usize) {
        self.x[2] = sp;
    }

    pub fn app_init_context(
        entry: usize,
        sp: usize,
        _kernel_satp: usize,
        kernel_sp: usize,
        trap_handler: usize,
    ) -> Self {
        let mut cx = Self {
            x: [0; 32],
            // `ertn` restores CRMD from PRMD: PPLV = 3 puts us back in user
            // mode, PIE = 1 re-enables interrupts (so the timer keeps firing).
            sstatus: PRMD_USER,
            sepc: entry,
            // Not used on LoongArch64: the kernel is reachable through DMW2.
            kernel_satp: 0,
            kernel_sp,
            trap_handler,
            kernel_tp: 0,
            kernel_gp: 0,
            // Fresh FP state: the first `f` instruction of the new program
            // finds all-zero registers and a zeroed `FCSR`.
            fp: [0; 32],
            fcsr: 0,
        };
        cx.set_sp(sp);
        cx
    }
}
