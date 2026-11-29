
//! Timer management: periodic ticks and sleep timeouts.
//!
//! The hardware timer is re-armed on every tick, and each tick is turned into
//! a call to [`axtask::on_timer_tick`] (via [`check_timer`]) so that tasks
//! blocked in `axtask::sleep()` (i.e. `nanosleep`/`clock_nanosleep`) are woken
//! up when their deadline expires.

/// Scheduling tick period: 100 Hz => 10 ms.
pub const TICK_INTERVAL_NANOS: u64 = 10_000_000;

/// Set the next timer trigger, [`TICK_INTERVAL_NANOS`] from now.
///
/// The delta is converted with the platform's own tick frequency (instead of a
/// hard-coded one) so that timer deadlines and `axtask::sleep` deadlines use
/// the same time base.
pub fn set_next_trigger() {
    #[cfg(target_arch = "riscv64")]
    {
        let delta = axhal::time::nanos_to_ticks(TICK_INTERVAL_NANOS).max(1);
        let next = axhal::time::current_ticks() + delta;
        crate::sbi::set_timer(next as usize);
    }
    #[cfg(target_arch = "loongarch64")]
    {
        // LoongArch has no SBI: the timer is programmed through `TCFG`
        // (bit 0 = enable, bit 1 = periodic, bits 63:2 = initial value) and
        // acknowledged through `TICLR`.  A periodic timer is exactly the
        // "tick every 10 ms" behaviour the rest of the kernel expects, and it
        // keeps firing while a syscall or the idle task blocks, which a
        // one-shot timer armed from the trap handler would also do but with
        // one extra CSR write per tick.
        let ticks = axhal::time::nanos_to_ticks(TICK_INTERVAL_NANOS).max(1);
        let tcfg = (ticks << 2) | 0b11;
        unsafe { core::arch::asm!("csrwr {0}, 0x41", inout(reg) tcfg => _) };
    }
}

/// Handle one timer tick.
///
/// Wakes up tasks whose sleep deadline has expired and advances the
/// scheduler's state (see [`axtask::on_timer_tick`]). Must be called with
/// interrupts disabled, which is the case inside the trap handler.
///
/// Without this call `axtask::sleep()` would never return: the wakeup events
/// live in `axtask`'s timer list and are only expired from here.
pub fn check_timer() {
    // 阶段 8：给 `/proc/interrupts` 累加时钟中断计数。这是唯一一个在
    // *两个* 架构上都走得到的"中断源"，所以计数放在这里而不是各自的
    // trap 入口里（那里已经在计数 `utime/stime` 了）。
    crate::drivers::irqstat::bump_timer();
    axtask::on_timer_tick();
}
