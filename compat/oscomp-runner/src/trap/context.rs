use riscv::register::sstatus::{self, SPP, Sstatus};

#[repr(C)]
#[derive(Debug)]
pub struct TrapContext {
    pub x: [usize; 32],
    pub sstatus: Sstatus,
    pub sepc: usize,
    pub kernel_satp: usize,
    pub kernel_sp: usize,
    pub trap_handler: usize,
    pub kernel_gp: usize,
}

const _: () = assert!(core::mem::offset_of!(TrapContext, kernel_gp) == 37 * 8);

impl TrapContext {
    pub fn set_sp(&mut self, sp: usize) {
        self.x[2] = sp;
    }
    pub fn app_init_context(
        entry: usize,
        sp: usize,
        kernel_page_table_root: usize,
        kernel_sp: usize,
        trap_handler: usize,
    ) -> Self {
        let sstatus = sstatus::read();
        // Set CPU privilege to User after trapping back (SPP = User)
        // In riscv 0.12, set_spp is a module-level unsafe function
        unsafe { sstatus::set_spp(SPP::User); }
        let sstatus = sstatus::read();
        let mut cx = Self {
            x: [0; 32],
            sstatus,
            sepc: entry,
            kernel_satp: (8usize << 60) | (kernel_page_table_root >> 12),
            kernel_sp,
            trap_handler,
            kernel_gp: 0,
        };
        cx.set_sp(sp);
        cx
    }
}
