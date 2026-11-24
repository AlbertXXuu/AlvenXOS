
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
    axtask::on_timer_tick();
}
