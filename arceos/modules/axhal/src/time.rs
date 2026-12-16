//! Time-related operations.

#[cfg(all(feature = "irq", not(target_arch = "loongarch64")))]
pub use axplat::time::set_oneshot_timer;
pub use axplat::time::{
    Duration, MICROS_PER_SEC, MILLIS_PER_SEC, NANOS_PER_MICROS, NANOS_PER_MILLIS, NANOS_PER_SEC,
    TimeValue, busy_wait, busy_wait_until, current_ticks, epochoffset_nanos, monotonic_time,
    monotonic_time_nanos, nanos_to_ticks, ticks_to_nanos, wall_time, wall_time_nanos,
};

/// Arm this CPU's TCFG for an absolute monotonic deadline in nanoseconds.
#[cfg(all(feature = "irq", target_arch = "loongarch64"))]
pub fn set_oneshot_timer(deadline_ns: u64) {
    // Use the platform clock's units. Round fractional ticks up before
    // sampling the local counter, which can already be past the deadline.
    let ticks = nanos_to_ticks(deadline_ns);
    let target = ticks.saturating_add(u64::from(ticks_to_nanos(ticks) < deadline_ns));
    let config = oneshot_tcfg(target, current_ticks());
    // SAFETY: write the local timer in one operation, with Periodic clear.
    // Pending interrupts are acknowledged separately through TICLR.
    unsafe { core::arch::asm!("csrwr {0}, 0x41", inout(reg) config => _) };
}

#[cfg(all(feature = "irq", target_arch = "loongarch64"))]
const fn oneshot_tcfg(target: u64, now: u64) -> u64 {
    // InitVal counts in multiples of four. An expired alarm still needs
    // a non-zero count, and bit zero enables the timer.
    let left = target.saturating_sub(now);
    let count = if left == 0 { 4 } else { left.saturating_add(3) & !3 };
    count | 1
}

#[cfg(all(feature = "irq", target_arch = "loongarch64"))]
const _: () = {
    assert!(oneshot_tcfg(1_000_000, 0) == 0xf_4241);
    assert!(oneshot_tcfg(9, 10) == 5);
    assert!(oneshot_tcfg(10, 10) == 5);
    assert!(oneshot_tcfg(14, 10) == 5);
    assert!(oneshot_tcfg(15, 10) == 9);
};

/// Called on the returning CPU with local interrupts disabled. Leave any
/// pending timer IRQ to its normal handler, which owns TICLR and accounting.
#[cfg(all(feature = "irq", target_arch = "loongarch64"))]
pub fn local_timer_needs_rearm() -> bool {
    let config: usize;
    let status: usize;
    // SAFETY: read the local TCFG before ESTAT. An enabled timer is left
    // alone even if it expires during this check. Neither read acknowledges it.
    unsafe {
        core::arch::asm!("csrrd {}, 0x41", out(reg) config);
        if config & 1 != 0 {
            return false;
        }
        core::arch::asm!("csrrd {}, 0x5", out(reg) status);
    }
    status & (1 << 11) == 0
}
