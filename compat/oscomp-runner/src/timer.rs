//! Timer management: periodic ticks and sleep timeouts.
//!
//! The hardware timer is re-armed on every tick, and each tick is turned into
//! a call to [`axtask::on_timer_tick`] (via [`check_timer`]) so that tasks
//! blocked in `axtask::sleep()` (i.e. `nanosleep`/`clock_nanosleep`) are woken
//! up when their deadline expires.

/// Scheduling tick period: 100 Hz => 10 ms.
pub const TICK_INTERVAL_NANOS: u64 = 10_000_000;

use alloc::collections::BTreeMap;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use axstd::sync::Mutex;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use core::time::Duration;

use crate::process::{self, Pid, ProcessState, ThreadGroup};

/// A CPU timer belongs to the thread group. Its remaining value changes
/// only when the scheduler accounts the applicable execution time.
#[derive(Clone, Copy, Default)]
pub struct CpuTimer {
    pub interval: Duration,
    pub left: Duration,
}

impl CpuTimer {
    pub fn charge(&mut self, elapsed: Duration) -> bool {
        if self.left.is_zero() { return false; }
        if self.left > elapsed {
            self.left -= elapsed;
            return false;
        }
        self.left = if self.interval.is_zero() { Duration::ZERO } else {
            // ITIMER values have microsecond precision. Preserve phase and
            // coalesce missed periods into one pending standard signal.
            let overrun = (elapsed - self.left).as_micros() % self.interval.as_micros();
            self.interval - Duration::from_micros(overrun as u64)
        };
        true
    }
}

struct RealTimer {
    group: Weak<Mutex<ThreadGroup>>,
    expires: Duration,
    interval: Duration,
}

static REAL_TIMERS: Mutex<BTreeMap<Pid, RealTimer>> = Mutex::new(BTreeMap::new());
static REAL_TIMER_WORKER_STARTED: AtomicBool = AtomicBool::new(false);
// The map owns the timers. This hint avoids locking or reading the clock
// on user return when no real-time alarm is armed.
static NEXT_REAL_EXPIRY: AtomicU64 = AtomicU64::new(u64::MAX);

fn deadline_ns(time: Duration) -> u64 {
    time.as_nanos().min(u64::MAX as u128) as u64
}

// Query or replace ITIMER_REAL. Report the previous value before changing it so
// concurrent callers and failing user copy-outs cannot partially arm a timer.
pub(crate) fn update_real_timer<E>(
    tgid: Pid,
    group: &Arc<Mutex<ThreadGroup>>,
    new: Option<(Duration, Duration)>,
    report_previous: impl FnOnce(Duration, Duration) -> Result<(), E>,
) -> Result<(), E> {
    let identity = Arc::downgrade(group);
    let mut timers = REAL_TIMERS.lock();
    let now = axhal::time::monotonic_time();
    let previous = timers
        .get(&tgid)
        .filter(|timer| timer.group.ptr_eq(&identity));
    let (interval, left) = previous.map_or((Duration::ZERO, Duration::ZERO), |timer| {
        (timer.interval, timer.expires.saturating_sub(now))
    });
    report_previous(interval, left)?;

    let Some((interval, value)) = new else {
        return Ok(());
    };
    if value.is_zero() {
        timers.remove(&tgid);
        if timers.is_empty() {
            NEXT_REAL_EXPIRY.store(u64::MAX, Ordering::Release);
        }
        return Ok(());
    }
    let expires = now.saturating_add(value);
    timers.insert(
        tgid,
        RealTimer {
            group: identity,
            expires,
            interval,
        },
    );
    NEXT_REAL_EXPIRY.fetch_min(deadline_ns(expires), Ordering::Release);
    drop(timers);
    if !REAL_TIMER_WORKER_STARTED.swap(true, Ordering::AcqRel) {
        axtask::spawn(real_timer_worker);
    }
    Ok(())
}

fn real_timer_worker() {
    let tick = Duration::from_nanos(TICK_INTERVAL_NANOS);
    loop {
        axtask::sleep(tick);
        // Drop weak entries from processes that exit with long alarms armed.
        if NEXT_REAL_EXPIRY.load(Ordering::Acquire) != u64::MAX {
            service_real_timers();
        }
    }
}

// A running user process may repeatedly enter and leave the kernel while
// the timer worker is runnable. Check the same deadlines before user return
// so an expired signal is available there. The worker serves sleeping tasks.
pub fn poll_real_timers() {
    let deadline = NEXT_REAL_EXPIRY.load(Ordering::Acquire);
    if deadline == u64::MAX || axhal::time::monotonic_time_nanos() < deadline {
        return;
    }
    service_real_timers();
}

fn service_real_timers() {
    let mut expired = Vec::new();
    {
        let mut timers = REAL_TIMERS.lock();
        let now = axhal::time::monotonic_time();
        let mut next = u64::MAX;
        timers.retain(|_, timer| {
            if timer.group.strong_count() == 0 {
                return false;
            }
            if timer.expires <= now {
                expired.push(timer.group.clone());
                if timer.interval.is_zero() {
                    return false;
                }
                let elapsed = now - timer.expires;
                let remainder = elapsed.as_micros() % timer.interval.as_micros();
                timer.expires =
                    now.saturating_add(timer.interval - Duration::from_micros(remainder as u64));
            }
            next = next.min(deadline_ns(timer.expires));
            true
        });
        NEXT_REAL_EXPIRY.store(next, Ordering::Release);
    }
    for group in expired.into_iter().filter_map(|group| group.upgrade()) {
        signal_group_timer(&group, crate::task::SIGALRM);
    }
}

fn queue_timer_signal(pcb: &process::ProcessControlBlock, signo: i32) {
    const SI_KERNEL: i32 = 0x80;
    let info = crate::cred::SigInfo::new(signo, SI_KERNEL, 0, 0, 0);
    let _ = crate::task::enqueue_private(pcb, info);
}

pub(crate) fn signal_group_timer(group: &Arc<Mutex<ThreadGroup>>, signo: usize) {
    let members = group.lock().threads.clone();
    let signal = signo as i32;
    let mut blocked_target = None;
    for tid in members {
        let target = { process::process_manager().lock().get(tid) };
        let Some(target) = target else { continue };
        let pcb = target.lock();
        if !Arc::ptr_eq(group, &pcb.thread_group) || pcb.state == ProcessState::Exited {
            continue;
        }
        if !pcb.signal_mask.lock().contains(signal) {
            queue_timer_signal(&pcb, signal);
            return;
        }
        blocked_target.get_or_insert_with(|| target.clone());
    }
    if let Some(target) = blocked_target {
        let pcb = target.lock();
        if pcb.state != ProcessState::Exited {
            queue_timer_signal(&pcb, signal);
        }
    }
}

/// Set the next timer trigger, [`TICK_INTERVAL_NANOS`] from now.
///
/// The delta is converted with the platform's own tick frequency (instead of a
/// hard-coded one) so that timer deadlines and `axtask::sleep` deadlines use
/// the same time base.
pub fn set_next_trigger() {
    #[cfg(target_arch = "riscv64")]
    {
        axtask::enable_deadline_clock(TICK_INTERVAL_NANOS);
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
#[cfg(target_arch = "loongarch64")]
pub fn check_timer() {
    // 阶段 8：给 `/proc/interrupts` 累加时钟中断计数。这是唯一一个在
    // *两个* 架构上都走得到的"中断源"，所以计数放在这里而不是各自的
    // trap 入口里（那里已经在计数 `utime/stime` 了）。
    crate::drivers::irqstat::bump_timer();
    axtask::on_timer_tick();
}


/// RISC-V uses hardware deadlines for sleepers as well as the scheduling clock.
#[cfg(target_arch = "riscv64")]
pub fn handle_deadline_interrupt() -> bool {
    crate::drivers::irqstat::bump_timer();
    axtask::on_deadline_interrupt()
}
