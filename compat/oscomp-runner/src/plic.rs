//! RISC-V Platform-Level Interrupt Controller (PLIC) driver.
//!
//! Before this module existed the runner had **no working external interrupt
//! source at all**: the platform crate
//! (`axplat-riscv64-qemu-virt/src/irq.rs`) only carries a `//! TODO: PLIC`
//! banner, its `set_enable()` merely logs a warning, and `S_EXT` traps were
//! dispatched to an empty `board::irq_handler()`.  `sstatus.SIE` /
//! `sie.SEIE` were set, but because every enable bit in the PLIC stayed 0 no
//! source could ever raise `scause == IRQ_S_EXTERNAL`.
//!
//! This driver implements the four pieces a PLIC needs — priority, enable
//! bitmap, per-context threshold and claim/complete — for the hart-0 S-mode
//! context, which is all a single-core `qemu-system-riscv64 -machine virt`
//! guest needs.
//!
//! Memory map (QEMU `virt`): PLIC at `0xC00_0000`, 1024 sources.  The
//! register block is already mapped as device memory by
//! `axmm::new_kernel_aspace()` (the MMIO ranges from the platform config are
//! mapped linearly at `phys_to_virt(paddr)`), so the accessors below are
//! plain volatile loads/stores.

use core::ptr::{read_volatile, write_volatile};

use axhal::mem::{pa, phys_to_virt};

/// Base physical address of the PLIC (QEMU `virt` machine).
pub const VIRT_PLIC: usize = 0xC00_0000;

/// Number of interrupt sources the PLIC can route.
pub const MAX_IRQS: usize = 1024;

// Register block layout, relative to [`VIRT_PLIC`].
const PRIORITY: usize = 0x0000_0000; // 4 * irq
const ENABLE: usize = 0x0000_2000; // 0x80 * context, one bit per source
const ENABLE_STRIDE: usize = 0x80;
const CONTEXT: usize = 0x0020_0000; // 0x1000 * context
const CONTEXT_STRIDE: usize = 0x1000;
const THRESHOLD: usize = 0x0;
const CLAIM_COMPLETE: usize = 0x4;

/// Hart 0, S-mode.  On QEMU `virt` each hart owns two contexts: M-mode
/// (`2 * hart`) and S-mode (`2 * hart + 1`).
const S_CONTEXT: usize = 1;

#[inline]
fn reg(offset: usize) -> *mut u32 {
    phys_to_virt(pa!(VIRT_PLIC + offset)).as_usize() as *mut u32
}

#[inline]
fn read(offset: usize) -> u32 {
    unsafe { read_volatile(reg(offset)) }
}

#[inline]
fn write(offset: usize, value: u32) {
    unsafe { write_volatile(reg(offset), value) }
}

#[inline]
fn enable_offset(irq: usize) -> usize {
    ENABLE + S_CONTEXT * ENABLE_STRIDE + (irq / 32) * 4
}

#[inline]
fn context_offset(offset: usize) -> usize {
    CONTEXT + S_CONTEXT * CONTEXT_STRIDE + offset
}

/// Initializes the PLIC in a quiescent state.
///
/// All sources start disabled and the claim threshold is 0, so a source only
/// starts firing once [`enable`] is called for it.  Pending bits are
/// read-only in the PLIC, so leftover requests simply stay masked until the
/// corresponding source is enabled.
pub fn init() {
    for word in 0..(MAX_IRQS / 32) {
        write(ENABLE + S_CONTEXT * ENABLE_STRIDE + word * 4, 0);
    }
    set_threshold(0);
    axlog::info!("PLIC initialized (hart0 S-mode context, threshold 0)");
}

/// Sets the arbitration priority of `irq` (0 = never fire, 7 = highest).
pub fn set_priority(irq: usize, priority: u32) {
    if irq == 0 || irq >= MAX_IRQS {
        return;
    }
    write(PRIORITY + irq * 4, priority);
}

/// Reads back the arbitration priority of `irq`.
#[allow(dead_code)] // part of the driver's public surface; used by future sources
pub fn priority(irq: usize) -> u32 {
    if irq == 0 || irq >= MAX_IRQS {
        return 0;
    }
    read(PRIORITY + irq * 4)
}

/// Gives `irq` a non-zero priority and unmasks it for the S-mode context.
pub fn enable(irq: usize, priority: u32) {
    if irq == 0 || irq >= MAX_IRQS {
        return;
    }
    set_priority(irq, priority);
    let off = enable_offset(irq);
    write(off, read(off) | (1 << (irq % 32)));
}

/// Masks `irq` again.
#[allow(dead_code)] // symmetric counterpart of `enable()`; unused while sources are fixed
pub fn disable(irq: usize) {
    if irq == 0 || irq >= MAX_IRQS {
        return;
    }
    let off = enable_offset(irq);
    write(off, read(off) & !(1 << (irq % 32)));
}

/// Returns whether `irq` is currently unmasked for the S-mode context.
#[allow(dead_code)] // introspection helper for debugging the enable bitmap
pub fn is_enabled(irq: usize) -> bool {
    irq != 0 && irq < MAX_IRQS && read(enable_offset(irq)) & (1 << (irq % 32)) != 0
}

/// Sets the S-mode claim threshold: an interrupt is only delivered when its
/// priority is strictly greater than this value.
pub fn set_threshold(threshold: u32) {
    write(context_offset(THRESHOLD), threshold);
}

/// Reads back the S-mode claim threshold.
#[allow(dead_code)] // introspection helper for debugging arbitration
pub fn threshold() -> u32 {
    read(context_offset(THRESHOLD))
}

/// Returns the highest-priority pending source that is allowed to interrupt
/// this context, or `0` if there is nothing to serve.
///
/// The claim operation also atomically clears the source's pending bit, so a
/// source is delivered at most once until [`complete`] is called.
pub fn claim() -> usize {
    read(context_offset(CLAIM_COMPLETE)) as usize
}

/// Signals end-of-interrupt for `irq`.
///
/// Must be called exactly once for every successful [`claim`], otherwise the
/// PLIC will never deliver that source again (and, depending on the source,
/// keep the gateway blocked forever).
pub fn complete(irq: usize) {
    if irq == 0 || irq >= MAX_IRQS {
        return;
    }
    write(context_offset(CLAIM_COMPLETE), irq as u32);
}
