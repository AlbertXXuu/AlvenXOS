
//! Timer management for scheduling.
//!
//! Provides periodic timer interrupts for task scheduling.

/// Set the next timer trigger.
pub fn set_next_trigger() {
    #[cfg(target_arch = "riscv64")]
    {
        let delta = axhal::time::nanos_to_ticks(1_000_000_000 / crate::config::TICKS_PER_SEC as u64) as usize;
        let current = riscv::register::time::read();
        crate::sbi::set_timer(current + delta);
    }
}

/// Check and handle timer events.
pub fn check_timer(in_user: bool) {
    let task = axtask::current();
    // Kernel-only tasks have no process accounting data.
    if !unsafe { task.task_ext_ptr() }.is_null() {
        let extension = axtask::TaskExtRef::<crate::TaskExtImpl>::task_ext(&*task);
        if extension.is_user {
            extension.cpu_times.account_tick(in_user);
        }
    }
    axtask::on_timer_tick();
}
