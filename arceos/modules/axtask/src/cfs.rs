//! CFS adapted from axsched 0.3.1 (arceos-org/axsched).
//! Licensed GPL-3.0-or-later OR Apache-2.0 OR MulanPSL-2.0, as upstream.
//! This version advances the queue's virtual runtime floor at dispatch and tick.

use alloc::{collections::BTreeMap, sync::Arc};
use core::ops::Deref;
use core::sync::atomic::{AtomicIsize, AtomicU64, Ordering};

use axsched::BaseScheduler;

/// task for CFS
pub struct CFSTask<T> {
    inner: T,
    vruntime: AtomicU64,
    running_since: AtomicU64,
    nice: AtomicIsize,
    id: AtomicIsize,
}

// https://elixir.bootlin.com/linux/latest/source/include/linux/sched/prio.h

const NICE_RANGE_POS: usize = 19; // MAX_NICE in Linux
const NICE_RANGE_NEG: usize = 20; // -MIN_NICE in Linux, the range of nice is [MIN_NICE, MAX_NICE]

// https://elixir.bootlin.com/linux/latest/source/kernel/sched/core.c

const NICE2WEIGHT_POS: [isize; NICE_RANGE_POS + 1] = [
    1024, 820, 655, 526, 423, 335, 272, 215, 172, 137, 110, 87, 70, 56, 45, 36, 29, 23, 18, 15,
];
const NICE2WEIGHT_NEG: [isize; NICE_RANGE_NEG + 1] = [
    1024, 1277, 1586, 1991, 2501, 3121, 3906, 4904, 6100, 7620, 9548, 11916, 14949, 18705, 23254,
    29154, 36291, 46273, 56483, 71755, 88761,
];

impl<T> CFSTask<T> {
    /// new with default values
    pub const fn new(inner: T) -> Self {
        Self {
            inner,
            vruntime: AtomicU64::new(0),
            running_since: AtomicU64::new(0),
            nice: AtomicIsize::new(0_isize),
            id: AtomicIsize::new(0_isize),
        }
    }

    fn get_weight(&self) -> isize {
        let nice = self.nice.load(Ordering::Acquire);
        if nice >= 0 {
            NICE2WEIGHT_POS[nice as usize]
        } else {
            NICE2WEIGHT_NEG[(-nice) as usize]
        }
    }

    fn get_id(&self) -> isize {
        self.id.load(Ordering::Acquire)
    }

    fn get_vruntime(&self) -> u64 {
        self.vruntime.load(Ordering::Acquire)
    }

    fn set_vruntime(&self, value: u64) {
        self.vruntime.store(value, Ordering::Release);
    }

    pub(crate) fn start_running(&self, now: u64) {
        self.running_since.store(now, Ordering::Release);
    }

    pub(crate) fn timeslice_check_due(&self, now: u64) -> bool {
        // Costly contended syscalls already enter the kernel frequently. Check
        // a runnable peer at millisecond granularity between periodic ticks.
        let start = self.running_since.load(Ordering::Acquire);
        start != 0 && now.saturating_sub(start) >= 1_000_000
    }

    /// A running task can yield or block repeatedly between timer ticks.
    /// Charge only its actual CPU interval, using the weight in effect then.
    pub(crate) fn account_runtime(&self, now: u64, keep_running: bool) {
        let previous = self
            .running_since
            .swap(if keep_running { now } else { 0 }, Ordering::AcqRel);
        if previous != 0 {
            let elapsed = now.saturating_sub(previous);
            let weighted = elapsed.saturating_mul(1024) / self.get_weight() as u64;
            self.vruntime.fetch_add(weighted, Ordering::AcqRel);
        }
    }

    fn set_priority(&self, nice: isize) {
        if self.running_since.load(Ordering::Acquire) != 0 {
            self.account_runtime(axhal::time::monotonic_time_nanos(), true);
        }
        self.nice.store(nice, Ordering::Release);
    }

    fn set_id(&self, id: isize) {
        self.id.store(id, Ordering::Release);
    }

    /// Returns a reference to the inner task struct.
    pub const fn inner(&self) -> &T {
        &self.inner
    }
}

impl<T> Deref for CFSTask<T> {
    type Target = T;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

/// A simple [Completely Fair Scheduler][1] (CFS).
///
/// [1]: https://en.wikipedia.org/wiki/Completely_Fair_Scheduler
pub struct CFScheduler<T> {
    ready_queue: BTreeMap<(u64, isize), Arc<CFSTask<T>>>, // (vruntime, taskid)
    min_vruntime: u64,
    id_pool: AtomicIsize,
}

impl<T> CFScheduler<T> {
    /// Creates a new empty [`CFScheduler`].
    pub const fn new() -> Self {
        Self {
            ready_queue: BTreeMap::new(),
            min_vruntime: 0,
            id_pool: AtomicIsize::new(0_isize),
        }
    }
    /// Bound a sleeper's virtual-time credit when it rejoins the ready queue.
    /// Otherwise many tasks waking together can each replay the whole time
    /// they slept before an already-runnable peer receives another slice.
    pub(crate) fn place_waking_task(&self, task: &CFSTask<T>) {
        let tick = axhal::time::NANOS_PER_SEC / axconfig::TICKS_PER_SEC as u64;
        task.vruntime
            .fetch_max(self.min_vruntime.saturating_sub(tick), Ordering::AcqRel);
    }

    /// get the name of scheduler
    pub fn scheduler_name() -> &'static str {
        "Completely Fair"
    }
}

impl<T> BaseScheduler for CFScheduler<T> {
    type SchedItem = Arc<CFSTask<T>>;

    fn init(&mut self) {}

    fn add_task(&mut self, task: Self::SchedItem) {
        let taskid = self.id_pool.fetch_add(1, Ordering::Release);
        task.set_vruntime(self.min_vruntime);
        task.set_id(taskid);
        self.ready_queue.insert((task.get_vruntime(), taskid), task);
    }

    fn remove_task(&mut self, task: &Self::SchedItem) -> Option<Self::SchedItem> {
        self.ready_queue
            .remove(&(task.get_vruntime(), task.get_id()))
    }

    fn pick_next_task(&mut self) -> Option<Self::SchedItem> {
        let ((runtime, _), task) = self.ready_queue.pop_first()?;
        self.min_vruntime = self.min_vruntime.max(runtime);
        Some(task)
    }

    fn put_prev_task(&mut self, prev: Self::SchedItem, _preempt: bool) {
        let taskid = self.id_pool.fetch_add(1, Ordering::Release);
        prev.account_runtime(axhal::time::monotonic_time_nanos(), false);
        prev.set_id(taskid);
        self.ready_queue.insert((prev.get_vruntime(), taskid), prev);
    }

    fn task_tick(&mut self, current: &Self::SchedItem) -> bool {
        current.account_runtime(axhal::time::monotonic_time_nanos(), true);
        let runtime = current.get_vruntime();
        if let Some(((next, _), _)) = self.ready_queue.first_key_value() {
            self.min_vruntime = self.min_vruntime.max(runtime.min(*next));
            runtime > *next
        } else {
            self.min_vruntime = self.min_vruntime.max(runtime);
            false
        }
    }

    fn set_priority(&mut self, task: &Self::SchedItem, prio: isize) -> bool {
        if (-20..=19).contains(&prio) {
            task.set_priority(prio);
            true
        } else {
            false
        }
    }
}

impl<T> Default for CFScheduler<T> {
    fn default() -> Self {
        Self::new()
    }
}
