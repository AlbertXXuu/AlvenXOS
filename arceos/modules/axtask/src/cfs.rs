//! CFS adapted from axsched 0.3.1 (arceos-org/axsched).
//! Licensed GPL-3.0-or-later OR Apache-2.0 OR MulanPSL-2.0, as upstream.
//! This version advances the queue's virtual runtime floor at dispatch and tick.

use alloc::{collections::BTreeMap, sync::Arc};
use core::ops::Deref;
use core::sync::atomic::{AtomicIsize, AtomicU16, AtomicU64, AtomicUsize, Ordering};

use crate::{RR_INTERVAL_NS, TaskPolicy};
use axsched::BaseScheduler;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ReadyKey {
    Realtime(core::cmp::Reverse<u8>, isize),
    Fair(u64, isize),
}

// Fair CPU time is shared recursively. The parent task and each active
// child subtree compete at one level. Sleeping branches leave the run queue.
struct FairBranch {
    parent: Option<Arc<FairBranch>>,
    id: u64,
    depth: usize,
    runtime: AtomicU64,
    floor: AtomicU64,
    // Includes sleeping siblings: a burst can wake them all before anyone
    // has run. Counting only the ready queue gives each early arrival credit.
    entities: AtomicUsize,
}

const MAX_FAIR_DEPTH: usize = 8;
static ROOT_BRANCHES: AtomicUsize = AtomicUsize::new(0);

fn entity_count(parent: Option<&Arc<FairBranch>>) -> &AtomicUsize {
    parent.map_or(&ROOT_BRANCHES, |node| &node.entities)
}

impl Drop for FairBranch {
    fn drop(&mut self) {
        entity_count(self.parent.as_ref()).fetch_sub(1, Ordering::Relaxed);
    }
}

impl FairBranch {
    fn child(parent: Option<&Arc<Self>>) -> Arc<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        // At the depth bound, treat further descendants as peers. This bounds
        // both work on a scheduling decision and metadata held by orphan chains.
        if let Some(parent) = parent.filter(|node| node.depth >= MAX_FAIR_DEPTH) {
            return parent.clone();
        }
        entity_count(parent).fetch_add(1, Ordering::Relaxed);
        Arc::new(Self {
            parent: parent.cloned(),
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            depth: parent.map_or(1, |node| node.depth + 1),
            runtime: AtomicU64::new(u64::MAX),
            floor: AtomicU64::new(0),
            entities: AtomicUsize::new(0),
        })
    }

    fn parent_id(&self) -> u64 {
        self.parent.as_ref().map_or(0, |node| node.id)
    }
}

// A group and a leaf may have the same runtime and numeric ID.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
enum Member {
    Group(u64),
    Leaf(isize),
}

type FairKey = (u64, u64, Member);

enum FairItem<T> {
    Group(Arc<FairBranch>),
    Leaf(Arc<CFSTask<T>>),
}

/// task for CFS
pub struct CFSTask<T> {
    inner: T,
    fair_branch: lazyinit::LazyInit<Arc<FairBranch>>,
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
            fair_branch: lazyinit::LazyInit::new(),
            vruntime: AtomicU64::new(0),
            running_since: AtomicU64::new(0),
            policy: AtomicU16::new(0),
            rr_runtime: AtomicU64::new(0),
            nice: AtomicIsize::new(0_isize),
            id: AtomicIsize::new(-1),
        }
    }

    pub(crate) fn inherit_branch(&self, parent: &Self) {
        let branch = self.fair_branch.init_once(FairBranch::child(parent.fair_branch.get()));
        branch.entities.fetch_add(1, Ordering::Relaxed);
    }

    fn group_id(&self) -> u64 {
        self.fair_branch.get().map_or(0, |node| node.id)
    }

    fn fair_path(&self) -> [(u64, Member); MAX_FAIR_DEPTH + 1] {
        let mut path = [(0, Member::Group(0)); MAX_FAIR_DEPTH + 1];
        let mut node = self.fair_branch.get();
        let depth = node.map_or(0, |group| group.depth);
        path[depth] = (self.get_vruntime(), Member::Leaf(self.get_id()));
        while let Some(group) = node {
            path[group.depth - 1] = (
                group.runtime.load(Ordering::Relaxed),
                Member::Group(group.id),
            );
            node = group.parent.as_ref();
        }
        path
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
            let mut branch = self.fair_branch.get();
            while let Some(group) = branch {
                group.runtime.fetch_add(weighted, Ordering::Relaxed);
                branch = group.parent.as_ref();
            }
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

impl<T> Drop for CFSTask<T> {
    fn drop(&mut self) {
        if let Some(branch) = self.fair_branch.get() {
            branch.entities.fetch_sub(1, Ordering::Relaxed);
        }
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
    // The first field of FairKey selects the parent queue. Each nonempty
    // branch has exactly one entry in that queue, irrespective of fan-out.
    fair: BTreeMap<FairKey, FairItem<T>>,
    published: BTreeMap<u64, u64>,
    min_vruntime: u64,
    id_pool: AtomicIsize,
}

impl<T> CFScheduler<T> {
    /// Creates a new empty [`CFScheduler`].
    pub const fn new() -> Self {
        Self {
            ready_queue: BTreeMap::new(),
            fair: BTreeMap::new(),
            published: BTreeMap::new(),
            min_vruntime: 0,
            id_pool: AtomicIsize::new(0_isize),
        }
    }
    fn floor_of(&self, group: Option<&Arc<FairBranch>>) -> u64 {
        group.map_or(self.min_vruntime, |node| node.floor.load(Ordering::Relaxed))
    }

    fn first_in(&self, group: u64) -> Option<(&FairKey, &FairItem<T>)> {
        self.fair
            .range((group, 0, Member::Group(0))..)
            .next()
            .filter(|(key, _)| key.0 == group)
    }

    fn next_fair(&self) -> Option<Arc<CFSTask<T>>> {
        let mut level = 0;
        loop {
            match self.first_in(level)?.1 {
                FairItem::Group(node) => level = node.id,
                FairItem::Leaf(task) => return Some(task.clone()),
            }
        }
    }

    /// Publish each nonempty child queue once in its parent, using the
    /// group's aggregate CPU time as its key. Empty subtrees own no entry.
    fn refresh(&mut self, mut group: Option<&Arc<FairBranch>>) {
        while let Some(node) = group {
            let parent = node.parent_id();
            let old = self.published.get(&node.id).copied();
            let candidate = self
                .first_in(node.id)
                .map(|_| node.runtime.load(Ordering::Relaxed));
            if old != candidate {
                if let Some(time) = old {
                    self.fair.remove(&(parent, time, Member::Group(node.id)));
                    self.published.remove(&node.id);
                }
                if let Some(time) = candidate {
                    self.published.insert(node.id, time);
                    self.fair.insert(
                        (parent, time, Member::Group(node.id)),
                        FairItem::Group(node.clone()),
                    );
                }
            }
            group = node.parent.as_ref();
        }
    }

    fn enqueue(&mut self, task: Arc<CFSTask<T>>) {
        if task.class_rank() > 0 {
            self.ready_queue.insert(task.ready_key(), task);
        } else {
            let key = (
                task.group_id(),
                task.get_vruntime(),
                Member::Leaf(task.get_id()),
            );
            self.fair.insert(key, FairItem::Leaf(task.clone()));
            self.refresh(task.fair_branch.get());
        }
    }

    fn dequeue(&mut self, task: &Arc<CFSTask<T>>) -> Option<Arc<CFSTask<T>>> {
        if task.class_rank() > 0 {
            return self.ready_queue.remove(&task.ready_key());
        }
        let key = (
            task.group_id(),
            task.get_vruntime(),
            Member::Leaf(task.get_id()),
        );
        let FairItem::Leaf(removed) = self.fair.remove(&key)? else {
            unreachable!()
        };
        self.refresh(task.fair_branch.get());
        Some(removed)
    }

    fn update_floors(&mut self, task: &CFSTask<T>) {
        let mut time = task.get_vruntime();
        let mut group = task.fair_branch.get();
        while let Some(node) = group {
            let ready = self.first_in(node.id).map_or(time, |(key, _)| key.1);
            node.floor.fetch_max(time.min(ready), Ordering::Relaxed);
            time = node.runtime.load(Ordering::Relaxed);
            group = node.parent.as_ref();
        }
        let ready = self.first_in(0).map_or(time, |(key, _)| key.1);
        self.min_vruntime = self.min_vruntime.max(time.min(ready));
    }

    pub(crate) fn account_departing(&mut self, task: &Arc<CFSTask<T>>) {
        task.account_runtime(axhal::time::monotonic_time_nanos(), false);
        self.refresh(task.fair_branch.get());
    }

    /// Share a scheduling tick of wakeup credit among the competing leaves
    /// and branches at each level. A lone sleeper keeps its latency allowance
    /// without letting a wide fork tree accumulate N ticks of earlier service.
    fn waking_floor(&self, group: Option<&Arc<FairBranch>>) -> u64 {
        let tick = axhal::time::NANOS_PER_SEC / axconfig::TICKS_PER_SEC as u64;
        let peers = entity_count(group).load(Ordering::Relaxed).max(1) as u64;
        self.floor_of(group).saturating_sub(tick / peers)
    }

    pub(crate) fn place_waking_task(&self, task: &CFSTask<T>) {
        task.vruntime.fetch_max(self.waking_floor(task.fair_branch.get()), Ordering::AcqRel);
        let mut group = task.fair_branch.get();
        while let Some(node) = group {
            node.runtime.fetch_max(self.waking_floor(node.parent.as_ref()), Ordering::Relaxed);
            group = node.parent.as_ref();
        }
    }

    pub(crate) fn change_policy(&mut self, task: &Arc<CFSTask<T>>, policy: TaskPolicy) -> bool {
        if task.policy() == policy {
            return false;
        }
        let queued = self.dequeue(task);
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
        if let Some(node) = task.fair_branch.get() {
            let floor = self.floor_of(node.parent.as_ref());
            let _ = node.runtime.compare_exchange(
                u64::MAX,
                floor,
                Ordering::Relaxed,
                Ordering::Relaxed,
            );
        }
        let taskid = self.id_pool.fetch_add(1, Ordering::Release);
        task.set_vruntime(self.floor_of(task.fair_branch.get()));
        task.set_id(taskid);
        self.enqueue(task);
    }

    fn remove_task(&mut self, task: &Self::SchedItem) -> Option<Self::SchedItem> {
        self.dequeue(task)
    }

    fn pick_next_task(&mut self) -> Option<Self::SchedItem> {
        if let Some((_, task)) = self.ready_queue.pop_first() {
            return Some(task);
        }
        let task = self.next_fair()?;
        self.update_floors(&task);
        self.dequeue(&task)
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
        self.enqueue(prev);
    }

    fn task_tick(&mut self, current: &Self::SchedItem) -> bool {
        current.account_runtime(axhal::time::monotonic_time_nanos(), true);
        if let Some((&ReadyKey::Realtime(next_prio, _), _)) = self.ready_queue.first_key_value() {
            return match current.ready_key() {
                ReadyKey::Realtime(prio, _) => {
                    next_prio < prio
                        || (next_prio == prio
                            && matches!(current.policy(), TaskPolicy::RoundRobin(_))
                            && current.rr_runtime.load(Ordering::Acquire) >= RR_INTERVAL_NS)
                }
                ReadyKey::Fair(..) => true,
            };
        }
        if current.class_rank() > 0 {
            return false;
        }
        self.refresh(current.fair_branch.get());
        self.update_floors(current);
        self.next_fair()
            .is_some_and(|next| next.fair_path() < current.fair_path())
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
