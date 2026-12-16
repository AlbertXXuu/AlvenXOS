use core::sync::atomic::{AtomicU64, Ordering};

use kernel_guard::NoOp;
use lazyinit::LazyInit;
use timer_list::{TimeValue, TimerEvent, TimerList};

use axhal::time::wall_time;

use crate::{AxTaskRef, select_run_queue};

static TIMER_TICKET_ID: AtomicU64 = AtomicU64::new(1);

percpu_static! {
    TIMER_LIST: LazyInit<TimerList<TaskWakeupEvent>> = LazyInit::new(),
    DEADLINE_CLOCK: DeadlineClock = DeadlineClock { period: 0, next_tick: 0 },

}

struct DeadlineClock {
    period: u64,
    next_tick: u64,
}

impl DeadlineClock {
    fn arm(&self, earliest: Option<TimeValue>) {
        // A zero period leaves the clock under the platform's periodic driver.
        if self.period == 0 { return; }
        let alarm = earliest.map(|wall| {
            (wall.as_nanos().min(u64::MAX as u128) as u64)
                .saturating_sub(axhal::time::epochoffset_nanos())
        });
        axhal::time::set_oneshot_timer(alarm.map_or(self.next_tick, |ns| ns.min(self.next_tick)));
    }
}

fn arm_clock(earliest: Option<TimeValue>) {
    DEADLINE_CLOCK.with_current(|clock| clock.arm(earliest));
}

pub fn enable_deadline_clock(period: u64) {
    assert!(period > 0);
    let _irq = kernel_guard::IrqSave::new();
    // SAFETY: local IRQs are disabled. This path must also avoid rescheduling
    // when it initializes the timer immediately before returning to userspace.
    let clock = unsafe { DEADLINE_CLOCK.current_ref_mut_raw() };
    if clock.period == period {
        // Reuse this CPU's earliest wakeup and existing tick phase. Never
        // advance the scheduler or expire events on the user-return path.
        #[cfg(target_arch = "loongarch64")]
        if axhal::time::local_timer_needs_rearm() {
            // SAFETY: the local IrqSave above covers both the read and rearm.
            let earliest = unsafe { TIMER_LIST.current_ref_raw().next_deadline() };
            clock.arm(earliest);
        }
        return;
    }
    clock.period = period;
    clock.next_tick = axhal::time::monotonic_time_nanos().saturating_add(period);
    let earliest = unsafe { TIMER_LIST.current_ref_raw().next_deadline() };
    clock.arm(earliest);
}

pub fn deadline_interrupt() -> bool {
    check_events();
    let now = axhal::time::monotonic_time_nanos();
    let tick = DEADLINE_CLOCK.with_current(|clock| {
        if clock.period == 0 || now < clock.next_tick { return false; }
        // Preserve the scheduler's cadence across short sleep alarms and IRQ latency.
        let periods = 1 + (now - clock.next_tick) / clock.period;
        clock.next_tick = clock.next_tick.saturating_add(periods.saturating_mul(clock.period));
        true
    });
    TIMER_LIST.with_current(|list| arm_clock(list.next_deadline()));
    tick
}

struct TaskWakeupEvent {
    ticket_id: u64,
    task: AxTaskRef,
}

impl TimerEvent for TaskWakeupEvent {
    fn callback(self, _now: TimeValue) {
        // Ignore the timer event if timeout was set but not triggered
        // (wake up by `WaitQueue::notify()`).
        // Judge if this timer event is still valid by checking the ticket ID.
        if self.task.timer_ticket() != self.ticket_id {
            // Timer ticket ID is not matched.
            // Just ignore this timer event and return.
            return;
        }

        // Timer ticket match.
        select_run_queue::<NoOp>(&self.task).unblock_task(self.task, true)
    }
}

pub fn set_alarm_wakeup(deadline: TimeValue, task: AxTaskRef) {
    TIMER_LIST.with_current(|timer_list| {
        let ticket_id = TIMER_TICKET_ID.fetch_add(1, Ordering::AcqRel);
        task.set_timer_ticket(ticket_id);
        let first = timer_list.next_deadline();
        timer_list.set(deadline, TaskWakeupEvent { ticket_id, task });
        if first.is_none_or(|old| deadline < old) { arm_clock(Some(deadline)); }
    })
}

pub fn check_events() {
    loop {
        let now = wall_time();
        let event = unsafe {
            // Safety: IRQs are disabled at this time.
            TIMER_LIST.current_ref_mut_raw()
        }
        .expire_one(now);
        if let Some((_deadline, event)) = event {
            event.callback(now);
        } else {
            break;
        }
    }
}

pub fn init() {
    TIMER_LIST.with_current(|timer_list| {
        timer_list.init_once(TimerList::new());
    });
}
