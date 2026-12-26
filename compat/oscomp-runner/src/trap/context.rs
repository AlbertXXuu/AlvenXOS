use riscv::register::sstatus::{self, FS, SPP, Sstatus};

/// Saved register state of one user task at a trap boundary.
///
/// The layout is shared with `trap.S`: the assembly saves/restores at the
/// fixed byte offsets written below (field index * 8), so **reordering the
/// fields here means editing `trap.S` as well**.
#[repr(C)]
#[derive(Debug)]
pub struct TrapContext {
    /// `x[0..32]`: the 32 integer registers (`x[0]` is hard-wired zero).
    pub x: [usize; 32],
    /// Saved `sstatus` (index 32).
    pub sstatus: Sstatus,
    /// Saved `sepc` (index 33).
    pub sepc: usize,
    /// Kernel page-table token (index 34).
    pub kernel_satp: usize,
    /// Kernel stack top of this task (index 35).
    pub kernel_sp: usize,
    /// Address of `trap_handler()` (index 36).
    pub trap_handler: usize,
    /// Kernel thread pointer saved on user entry (index 37). User code
    /// (glibc TLS) may clobber tp, so the trampoline must restore the
    /// kernel tp before entering Rust trap handling.
    pub kernel_tp: usize,
    /// Kernel global pointer / per-CPU base (index 38). ArceOS percpu uses
    /// gp on RISC-V, while user code has its own gp.
    pub kernel_gp: usize,
    /// `f[0..32]`: the 32 floating-point registers (index 39..71).
    ///
    /// Without these a task switch silently corrupts every FP value of the
    /// outgoing task — glibc's `printf("%f")`, `sqrt()`, `strtod()` and any
    /// user code compiled with `-march=rv64gc` would produce wrong results.
    /// `trap.S` only touches them when `sstatus.FS != 0` (executing an `f`
    /// instruction with `FS = Off` raises an illegal-instruction trap).
    pub fp: [u64; 32],
    /// The FP control/status register (`fcsr`, index 71).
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
        kernel_satp: usize,
        kernel_sp: usize,
        trap_handler: usize,
    ) -> Self {
        // 阶段 8 修正：用户陷阱上下文的 sstatus 必须是"准备 sret 到 U-mode"
        // 的形状，不能直接抄内核当前的 sstatus：
        //
        //  * SPP = User   —— sret 之后回到用户态；
        //  * SPIE = 1     —— sret 用 SPIE 恢复 U-mode 的中断使能，必须为 1；
        //  * SIE = 0      —— 关键：`__restore` 会在 sret 之前 `csrw sstatus`，
        //    若 SIE=1，trampoline 里就开着中断，定时器可以插进来并把
        //    trampoline 自己的现场当成用户现场保存（见 trap.S 的说明）。
        //
        // FS/XS/SUM 等位沿用内核当前值（浮点/向量寄存器可见性与 S-mode 访问
        // 用户页的能力），只是把上面三位掰成用户态该有的样子。为了不改动
        // 内核本身的中断开关，构造完立刻把 SIE 恢复回去。
        // 浮点单元：`sstatus.FS` 必须非 `Off`，否则用户态第一条 `f` 指令就
        // 触发非法指令异常（Linux 在 exec 时同样把 FS 置为 Initial）。
        // `Initial` 表示"FP 寄存器内容是初始值、还没写脏"，第一次写会置
        // `Dirty`，`trap.S` 据此决定要不要真的保存 f 寄存器。
        let kernel_sie = sstatus::read().sie();
        let kernel_fs = sstatus::read().fs();
        unsafe {
            sstatus::set_spp(SPP::User);
            sstatus::set_spie();
            sstatus::clear_sie();
            sstatus::set_fs(FS::Initial);
        }
        let sstatus = sstatus::read();
        unsafe { sstatus::set_fs(kernel_fs) };
        if kernel_sie {
            unsafe { sstatus::set_sie() };
        }
        // `kernel_satp` is passed as the physical root address, but the
        // hardware CSR expects the Sv39 mode bits and the PPN. Without this
        // conversion the first trap switches to Bare mode and jumps to an
        // unmapped kernel address.
        let kernel_satp = (8usize << 60) | (kernel_satp >> 12);

        let mut cx = Self {
            x: [0; 32],
            sstatus,
            sepc: entry,
            kernel_satp,
            kernel_sp,
            trap_handler,
            kernel_tp: 0,
            kernel_gp: 0,
            // Fresh FP state: the first `f` instruction of the new program
            // finds all-zero registers and a zeroed `fcsr`.
            fp: [0; 32],
            fcsr: 0,
        };
        cx.set_sp(sp);
        cx
    }
}
