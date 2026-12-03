//! CFS adapted from axsched 0.3.1 (arceos-org/axsched).
//! Licensed GPL-3.0-or-later OR Apache-2.0 OR MulanPSL-2.0, as upstream.
//! This version advances the queue's virtual runtime floor at dispatch and tick.

use alloc::{collections::BTreeMap, sync::Arc};
use core::ops::Deref;
use core::sync::atomic::{AtomicIsize, AtomicU16, AtomicU64, Ordering};

use crate::{RR_INTERVAL_NS, TaskPolicy};
use axsched::BaseScheduler;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ReadyKey {
    Realtime(core::cmp::Reverse<u8>, isize),
    Fair(u64, isize),
}

/// task for CFS
pub struct CFSTask<T> {
    inner: T,
    vruntime: AtomicU64,
    running_since: AtomicU64,
    policy: AtomicU16,
    rr_runtime: AtomicU64,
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
            policy: AtomicU16::new(0),
            rr_runtime: AtomicU64::new(0),
            nice: AtomicIsize::new(0_isize),
            id: AtomicIsize::new(-1),
        }
    }

    fn get_weight(&self) -> isize {
        if self.policy() == TaskPolicy::Idle {
            return 3;
        }
        let nice = self.nice.load(Ordering::Acquire);
        if nice >= 0 {
            NICE2WEIGHT_POS[nice as usize]
        } else {
            NICE2WEIGHT_NEG[(-nice) as usize]
        }
    }

    fn policy(&self) -> TaskPolicy {
        match self.policy.load(Ordering::Acquire) {
            0 => TaskPolicy::Fair,
            1 => TaskPolicy::Idle,
            n if n & 0x200 != 0 => TaskPolicy::RoundRobin(n as u8),
            n => TaskPolicy::Fifo(n as u8),
        }
    }

    pub(crate) fn class_rank(&self) -> i16 {
        match self.policy() {
            TaskPolicy::Idle => -1,
            TaskPolicy::Fair => 0,
            TaskPolicy::Fifo(p) | TaskPolicy::RoundRobin(p) => i16::from(p),
        }
    }

    fn ready_key(&self) -> ReadyKey {
        match self.policy() {
            TaskPolicy::Fair => ReadyKey::Fair(self.get_vruntime(), self.get_id()),
            TaskPolicy::Idle => ReadyKey::Fair(self.get_vruntime(), self.get_id()),
            TaskPolicy::Fifo(p) | TaskPolicy::RoundRobin(p) => {
                ReadyKey::Realtime(core::cmp::Reverse(p), self.get_id())
            }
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
            match self.policy() {
                TaskPolicy::RoundRobin(_) => {
                    self.rr_runtime.fetch_add(elapsed, Ordering::AcqRel);
                    return;
                }
                TaskPolicy::Fifo(_) => return,
                _ => {}
            }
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
    ready_queue: BTreeMap<ReadyKey, Arc<CFSTask<T>>>,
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
        let lag = axhal::time::NANOS_PER_SEC / axconfig::TICKS_PER_SEC as u64;
        task.vruntime
            .fetch_max(self.min_vruntime.saturating_sub(lag), Ordering::AcqRel);
    }

    pub(crate) fn change_policy(&mut self, task: &Arc<CFSTask<T>>, policy: TaskPolicy) -> bool {
        if task.policy() == policy {
            return false;
        }
        let queued = self.ready_queue.remove(&task.ready_key());
        if task.running_since.load(Ordering::Acquire) != 0 {
            task.account_runtime(axhal::time::monotonic_time_nanos(), true);
        }
        if task.class_rank() > 0 && matches!(policy, TaskPolicy::Fair | TaskPolicy::Idle) {
            self.place_waking_task(task);
        }
        task.policy.store(
            match policy {
                TaskPolicy::Fair => 0,
                TaskPolicy::Idle => 1,
                TaskPolicy::Fifo(p) => 0x100 + u16::from(p),
                TaskPolicy::RoundRobin(p) => 0x200 + u16::from(p),
            },
            Ordering::Release,
        );
        task.rr_runtime.store(0, Ordering::Release);
        let runnable = queued.is_some() || task.running_since.load(Ordering::Acquire) != 0;
        if let Some(task) = queued {
            self.put_prev_task(task, false);
        }
        runnable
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
        self.ready_queue.insert(task.ready_key(), task);
    }

    fn remove_task(&mut self, task: &Self::SchedItem) -> Option<Self::SchedItem> {
        self.ready_queue.remove(&task.ready_key())
    }

    fn pick_next_task(&mut self) -> Option<Self::SchedItem> {
        let (key, task) = self.ready_queue.pop_first()?;
        if let ReadyKey::Fair(runtime, _) = key {
            self.min_vruntime = self.min_vruntime.max(runtime);
        }
        Some(task)
    }

    fn put_prev_task(&mut self, prev: Self::SchedItem, preempt: bool) {
        prev.account_runtime(axhal::time::monotonic_time_nanos(), false);
        // A higher-priority preemption preserves a FIFO thread's place. A
        // wakeup or voluntary yield goes to the tail at its own priority.
        let preserve = preempt
            && match prev.policy() {
                TaskPolicy::Fifo(_) => true,
                TaskPolicy::RoundRobin(_) => {
                    prev.rr_runtime.load(Ordering::Acquire) < RR_INTERVAL_NS
                }
                _ => false,
            };
        if !preserve {
            prev.set_id(self.id_pool.fetch_add(1, Ordering::Release));
            if prev.rr_runtime.load(Ordering::Acquire) >= RR_INTERVAL_NS {
                prev.rr_runtime.store(0, Ordering::Release);
            }
        }
        self.ready_queue.insert(prev.ready_key(), prev);
    }

    fn task_tick(&mut self, current: &Self::SchedItem) -> bool {
        current.account_runtime(axhal::time::monotonic_time_nanos(), true);
        let next = self.ready_queue.first_key_value().map(|(key, _)| *key);
        if let ReadyKey::Fair(runtime, _) = current.ready_key() {
            match next {
                Some(ReadyKey::Fair(next, _)) => {
                    self.min_vruntime = self.min_vruntime.max(runtime.min(next))
                }
                None => self.min_vruntime = self.min_vruntime.max(runtime),
                _ => {}
            }
        }
        match (current.ready_key(), next) {
            (_, None) => false,
            (ReadyKey::Realtime(current_prio, _), Some(ReadyKey::Realtime(next_prio, _))) => {
                next_prio < current_prio
                    || (next_prio == current_prio
                        && matches!(current.policy(), TaskPolicy::RoundRobin(_))
                        && current.rr_runtime.load(Ordering::Acquire) >= RR_INTERVAL_NS)
            }
            (key, Some(next)) => next < key,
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
