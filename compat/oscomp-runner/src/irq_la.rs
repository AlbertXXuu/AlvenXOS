//! QEMU LoongArch virt routes UART0 through PCH PIC source 2 to ExtIOI.

use core::arch::asm;
use core::ptr::{read_volatile, write_volatile};

use axhal::mem::{pa, phys_to_virt};

use crate::{drivers::irqstat, uart_rx};

pub use uart_rx::{read_stdin, stdin_ready};

const UART_SOURCE: usize = 2;
const UART_MASK: u32 = 1 << UART_SOURCE;
const PCH_MASK: usize = 0x20;
const PCH_HTMSI_ENABLE: usize = 0x40;
const PCH_EDGE: usize = 0x60;
const PCH_ROUTE: usize = 0x100;
const PCH_VECTOR: usize = 0x200;
const PCH_POLARITY: usize = 0x3e0;

const IOCSR_MISC: usize = 0x420;
const MISC_EXTIOI_ENABLE: u64 = 1 << 48;
const EXTIOI_IPMAP: usize = 0x14c0;
const EXTIOI_ENABLE: usize = 0x1600;
const EXTIOI_COREISR: usize = 0x1800;
const EXTIOI_COREMAP: usize = 0x1c00;

/// The ExtIOI IP0 output is wired to CPU line HWI0 (ESTAT/ECFG bit 2).
pub const CPU_PENDING_MASK: usize = 1 << 2;

fn pch_reg<T>(offset: usize) -> *mut T {
    phys_to_virt(pa!(axconfig::devices::PCH_PIC_PADDR + offset))
        .as_mut_ptr()
        .cast()
}

fn pch_update(offset: usize, clear: u32, set: u32) {
    let reg = pch_reg::<u32>(offset);
    unsafe { write_volatile(reg, (read_volatile(reg) & !clear) | set) };
}

fn iocsr_read(addr: usize) -> u32 {
    let value: u32;
    unsafe { asm!("iocsrrd.w {value}, {addr}", value = out(reg) value, addr = in(reg) addr) };
    value
}

fn iocsr_write(addr: usize, value: u32) {
    unsafe { asm!("iocsrwr.w {value}, {addr}", value = in(reg) value, addr = in(reg) addr) };
}

pub fn init() {
    // Keep the source masked while setting its level, polarity and vector.
    pch_update(PCH_MASK, 0, UART_MASK);
    pch_update(PCH_EDGE, UART_MASK, 0);
    pch_update(PCH_POLARITY, UART_MASK, 0);
    unsafe {
        write_volatile(pch_reg::<u8>(PCH_ROUTE + UART_SOURCE), 1);
        write_volatile(pch_reg::<u8>(PCH_VECTOR + UART_SOURCE), UART_SOURCE as u8);
    }
    pch_update(PCH_HTMSI_ENABLE, 0, UART_MASK);

    // Route vectors 0..31 to IP0 and this UART vector to CPU0.
    iocsr_write(EXTIOI_IPMAP, (iocsr_read(EXTIOI_IPMAP) & !0xff) | 1);
    let core_shift = UART_SOURCE * 8;
    let coremap = (iocsr_read(EXTIOI_COREMAP) & !(0xff << core_shift)) | (1 << core_shift);
    iocsr_write(EXTIOI_COREMAP, coremap);
    let misc: u64;
    unsafe {
        asm!("iocsrrd.d {value}, {addr}", value = out(reg) misc, addr = in(reg) IOCSR_MISC);
        asm!(
            "iocsrwr.d {value}, {addr}",
            value = in(reg) misc | MISC_EXTIOI_ENABLE,
            addr = in(reg) IOCSR_MISC,
        );
    }
    iocsr_write(EXTIOI_ENABLE, iocsr_read(EXTIOI_ENABLE) | UART_MASK);

    irqstat::register(UART_SOURCE, "uart0");
    uart_rx::init();
    pch_update(PCH_MASK, UART_MASK, 0);
    // Unmask HWI0 without changing the other ECFG bits.
    unsafe {
        asm!(
            "csrxchg {value}, {mask}, 0x4",
            value = inout(reg) CPU_PENDING_MASK => _,
            mask = in(reg) CPU_PENDING_MASK,
        );
    }
    axlog::info!("UART0 receive interrupt enabled (PCH PIC source {UART_SOURCE})");
}

pub fn handle_external() {
    if iocsr_read(EXTIOI_COREISR) & UART_MASK == 0 {
        irqstat::bump_unhandled();
        return;
    }

    // Acknowledge the ExtIOI latch before draining the level-triggered UART.
    // A byte arriving after the FIFO becomes empty can then raise a new IRQ.
    iocsr_write(EXTIOI_COREISR, UART_MASK);
    irqstat::bump(UART_SOURCE);
    uart_rx::handle();
}
