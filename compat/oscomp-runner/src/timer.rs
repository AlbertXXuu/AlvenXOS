
//! Timer management: periodic ticks and sleep timeouts.
//!
//! The hardware timer is re-armed on every tick, and each tick is turned into
//! a call to [`axtask::on_timer_tick`] (via [`check_timer`]) so that tasks
//! blocked in `axtask::sleep()` (i.e. `nanosleep`/`clock_nanosleep`) are woken
//! up when their deadline expires.

/// Scheduling tick period: 100 Hz => 10 ms.
pub const TICK_INTERVAL_NANOS: u64 = 10_000_000;

/// Encodes a periodic `TCFG` value for `ticks` timer counts.
///
/// Bit 0 = `En` (enable), bit 1 = `Periodic`, `TCFG[63:2]` = `InitVal >> 2`.
/// The register therefore stores the count **directly** (the `>> 2` is already
/// part of the field layout, exactly like
/// `loongArch64::register::tcfg::set_init_val` which writes `val >> 2` at bit 2).
/// Shifting the tick count left by two would program a period four times too
/// long — the timer still fires, the guest clock just crawls (that bug made the
/// 10 ms tick arrive every ~590 µs of *guest* time while 40 ms of real time
/// passed).
///
/// `ticks` smaller than 4 cannot be represented (the field has a granularity of
/// 4 counts), so it is clamped to 4.
#[cfg(target_arch = "loongarch64")]
const fn encode_tcfg(ticks: usize) -> usize {
    let ticks = if ticks < 4 { 4 } else { ticks };
    (ticks & !0b11) | 0b11
}

// 把编码钉死在编译期：10 ms @ 100 MHz = 1_000_000 tick = 0xF_4240，
// 编码后必须是 0xF_4243（`InitVal >> 2 = 0x3D090` 落在 [63:2]，低两位 = 使能|周期）。
// 这条断言就是为了防止有人再把 `<< 2` 改回来。
#[cfg(target_arch = "loongarch64")]
const _: () = {
    assert!(encode_tcfg(1_000_000) == 0xf_4243);
    assert!(encode_tcfg(0) == 0b111); // < 4 被抬到 4
    assert!(encode_tcfg(4) == 0b111);
    assert!((encode_tcfg(1_000_000) & 0b11) == 0b11); // En + Periodic
};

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
        // one extra CSR write per tick.  See [`encode_tcfg`].
        let ticks = axhal::time::nanos_to_ticks(TICK_INTERVAL_NANOS) as usize;
        let tcfg = encode_tcfg(ticks);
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
