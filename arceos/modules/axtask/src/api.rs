//! Task APIs for multi-task configuration.

use alloc::{string::String, sync::Arc};
use core::sync::atomic::{AtomicUsize, Ordering};

use kernel_guard::NoPreemptIrqSave;

pub(crate) use crate::run_queue::{current_run_queue, select_run_queue};

#[doc(cfg(feature = "multitask"))]
pub use crate::task::{CurrentTask, TaskId, TaskInner};
#[doc(cfg(feature = "multitask"))]
pub use crate::task_ext::{TaskExtMut, TaskExtRef};
#[doc(cfg(feature = "multitask"))]
pub use crate::wait_queue::WaitQueue;
#[doc(cfg(feature = "multitask"))]
pub use crate::signal::{
    SignalInfo, SigAction, SigSet, SignalAction,
    MAX_SIGNUM, SIG_DFL, SIG_IGN,
    register_signal_info, unregister_signal_info, get_signal_info,
    send_signal_to_task, current_signal_info, init_current_signal_info,
};

/// The reference type of a task.
pub type AxTaskRef = Arc<AxTask>;

/// The wrapper type for [`cpumask::CpuMask`] with SMP configuration.
pub type AxCpuMask = cpumask::CpuMask<{ axconfig::plat::MAX_CPU_NUM }>;

/// Type of the task switch hook (callback).
///
/// The hook receives the task being switched **out** (`prev`) and the task
/// being switched **in** (`next`). It is invoked right before the actual
/// context switch, with IRQs disabled.
pub type TaskSwitchHook = fn(prev: &TaskInner, next: &TaskInner);

/// The globally registered task switch hook, `0` means "not registered".
static TASK_SWITCH_HOOK: AtomicUsize = AtomicUsize::new(0);

/// Registers (or clears, by passing `None`) the global task switch hook.
///
/// This is only meant for debugging/observability code, e.g. printing
/// `from_pid -> to_pid` on every context switch.
#[doc(cfg(feature = "multitask"))]
pub fn set_task_switch_hook(hook: Option<TaskSwitchHook>) {
    TASK_SWITCH_HOOK.store(hook.map_or(0, |f| f as usize), Ordering::Release);
}

/// Invokes the registered task switch hook, if any.
pub(crate) fn notify_task_switch(prev: &TaskInner, next: &TaskInner) {
    let addr = TASK_SWITCH_HOOK.load(Ordering::Acquire);
    if addr != 0 {
        // SAFETY: only a valid `TaskSwitchHook` (a thin function pointer) can
        // be stored into `TASK_SWITCH_HOOK` by `set_task_switch_hook()`.
        let hook: TaskSwitchHook = unsafe { core::mem::transmute(addr) };
        hook(prev, next);
    }
}

cfg_if::cfg_if! {
    if #[cfg(feature = "sched-rr")] {
        const MAX_TIME_SLICE: usize = 5;
        pub(crate) type AxTask = axsched::RRTask<TaskInner, MAX_TIME_SLICE>;
        pub(crate) type Scheduler = axsched::RRScheduler<TaskInner, MAX_TIME_SLICE>;
    } else if #[cfg(feature = "sched-cfs")] {
        pub(crate) type AxTask = crate::cfs::CFSTask<TaskInner>;
        pub(crate) type Scheduler = crate::cfs::CFScheduler<TaskInner>;
    } else {
        // If no scheduler features are set, use FIFO as the default.
        pub(crate) type AxTask = axsched::FifoTask<TaskInner>;
        pub(crate) type Scheduler = axsched::FifoScheduler<TaskInner>;
    }
}

#[cfg(feature = "preempt")]
struct KernelGuardIfImpl;

#[cfg(feature = "preempt")]
#[crate_interface::impl_interface]
impl kernel_guard::KernelGuardIf for KernelGuardIfImpl {
    fn disable_preempt() {
        if let Some(curr) = current_may_uninit() {
            curr.disable_preempt();
        }
    }

    fn enable_preempt() {
        if let Some(curr) = current_may_uninit() {
            curr.enable_preempt(true);
        }
    }
}

/// Gets the current task, or returns [`None`] if the current task is not
/// initialized.
pub fn current_may_uninit() -> Option<CurrentTask> {
    CurrentTask::try_get()
}

/// Gets the current task.
///
/// # Panics
///
/// Panics if the current task is not initialized.
pub fn current() -> CurrentTask {
    CurrentTask::get()
}

/// Initializes the task scheduler (for the primary CPU).
pub fn init_scheduler() {
    info!("Initialize scheduling...");

    // Initialize the cpu count information.
    init_cpu_mask_full();

    // Initialize the run queue.
    crate::run_queue::init();
    #[cfg(feature = "irq")]
    crate::timers::init();

    info!("  use {} scheduler.", Scheduler::scheduler_name());
}

/// The full CPU mask of the system.
static CPU_MASK_FULL: lazyinit::LazyInit<AxCpuMask> = lazyinit::LazyInit::new();

/// Gets the cpu count information and initializes related data structures.
fn init_cpu_mask_full() {
    let cpu_num = axhal::cpu_num();
    let mut cpumask = AxCpuMask::new();
    for cpu_id in 0..cpu_num {
        cpumask.set(cpu_id, true);
    }

    CPU_MASK_FULL.call_once(|| cpumask);
}

pub(crate) fn cpu_mask_full() -> AxCpuMask {
    *CPU_MASK_FULL.get().expect("CPU mask not initialized")
}

/// Initializes the task scheduler for secondary CPUs.
pub fn init_scheduler_secondary() {
    crate::run_queue::init_secondary();
    #[cfg(feature = "irq")]
    crate::timers::init();
}

/// Handles periodic timer ticks for the task manager.
///
/// For example, advance scheduler states, checks timed events, etc.
#[cfg(feature = "irq")]
#[doc(cfg(feature = "irq"))]
pub fn on_timer_tick() {
    use kernel_guard::NoOp;
    crate::timers::check_events();
    // Since irq and preemption are both disabled here,
    // we can get current run queue with the default `kernel_guard::NoOp`.
    current_run_queue::<NoOp>().scheduler_timer_tick();
}

/// Schedule timer interrupts at the earlier of a task deadline and the next tick.
#[cfg(feature = "irq")]
pub use crate::timers::enable_deadline_clock;

/// Service a one-shot interrupt. Only periodic ticks advance scheduler accounting.
#[cfg(feature = "irq")]
pub fn on_deadline_interrupt() -> bool {
    if !crate::timers::deadline_interrupt() { return false; }
    current_run_queue::<kernel_guard::NoOp>().scheduler_timer_tick();
    true
}

/// Non-owning handle used by a PCB to address its scheduled task.
pub type WeakTaskRef = alloc::sync::Weak<AxTask>;

/// Ready-queue class. Higher realtime priorities run before lower ones.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TaskPolicy {
    #[default]
    Fair,
    Idle,
    Fifo(u8),
    RoundRobin(u8),
}

pub const RR_INTERVAL_NS: u64 = 100_000_000;

/// Apply a policy to a particular thread, including when it is runnable.
#[cfg(feature = "sched-cfs")]
pub fn set_task_policy(task: &AxTaskRef, policy: TaskPolicy) {
    crate::run_queue::update_task_schedule(task, |s| s.change_policy(task, policy));
}

/// Update the weight on the run queue that actually owns the target.
#[cfg(feature = "sched-cfs")]
pub fn set_task_nice(task: &AxTaskRef, nice: isize) {
    use axsched::BaseScheduler;
    crate::run_queue::update_task_schedule(task, |s| s.set_priority(task, nice));
}

/// Put a newly spawned user task in the fair-share tree of its caller.
#[cfg(feature = "sched-cfs")]
pub fn inherit_fair_share(task: &AxTaskRef) {
    task.inherit_branch(current().as_task_ref());
}

/// Adds the given task to the run queue, returns the task reference.
pub fn spawn_task(task: TaskInner) -> AxTaskRef {
    spawn_task_with(task, |_| {})
}

/// Install a PCB binding before the new task can start executing.
pub fn spawn_task_with(task: TaskInner, bind: impl FnOnce(&AxTaskRef)) -> AxTaskRef {
    let task_ref = task.into_arc();
    bind(&task_ref);
    select_run_queue::<NoPreemptIrqSave>(&task_ref).add_task(task_ref.clone());
    task_ref
}

/// Spawns a new task with the given parameters.
///
/// Returns the task reference.
pub fn spawn_raw<F>(f: F, name: String, stack_size: usize) -> AxTaskRef
where
    F: FnOnce() + Send + 'static,
{
    spawn_task(TaskInner::new(f, name, stack_size))
}

/// Spawns a new task with the default parameters.
///
/// The default task name is an empty string. The default task stack size is
/// [`axconfig::TASK_STACK_SIZE`].
///
/// Returns the task reference.
pub fn spawn<F>(f: F) -> AxTaskRef
where
    F: FnOnce() + Send + 'static,
{
    spawn_raw(f, "".into(), axconfig::TASK_STACK_SIZE)
}

/// Set the priority for current task.
///
/// The range of the priority is dependent on the underlying scheduler. For
/// example, in the [CFS] scheduler, the priority is the nice value, ranging from
/// -20 to 19.
///
/// Returns `true` if the priority is set successfully.
///
/// [CFS]: https://en.wikipedia.org/wiki/Completely_Fair_Scheduler
pub fn set_priority(prio: isize) -> bool {
    current_run_queue::<NoPreemptIrqSave>().set_current_priority(prio)
}

/// Honor a scheduler decision after a user-mode timer interrupt.
pub fn preempt_if_pending() {
    #[cfg(feature = "preempt")]
    TaskInner::current_check_preempt_pending();
}

/// Check for a runnable peer at a safe return-to-user boundary.
pub fn check_user_timeslice() {
    #[cfg(all(feature = "sched-cfs", feature = "preempt", feature = "irq"))]
    if current().as_task_ref().timeslice_check_due(axhal::time::monotonic_time_nanos()) {
        current_run_queue::<NoPreemptIrqSave>().scheduler_timer_tick();
    }
}

/// Set the affinity for the current task.
/// [`AxCpuMask`] is used to specify the CPU affinity.
/// Returns `true` if the affinity is set successfully.
///
/// TODO: support set the affinity for other tasks.
pub fn set_current_affinity(cpumask: AxCpuMask) -> bool {
    if cpumask.is_empty() {
        false
    } else {
        let curr = current().clone();

        curr.set_cpumask(cpumask);
        // After setting the affinity, we need to check if current cpu matches
        // the affinity. If not, we need to migrate the task to the correct CPU.
        #[cfg(feature = "smp")]
        if !cpumask.get(axhal::percpu::this_cpu_id()) {
            const MIGRATION_TASK_STACK_SIZE: usize = 4096;
            // Spawn a new migration task for migrating.
            let migration_task = TaskInner::new(
                move || crate::run_queue::migrate_entry(curr),
                "migration-task".into(),
                MIGRATION_TASK_STACK_SIZE,
            )
            .into_arc();

            // Migrate the current task to the correct CPU using the migration task.
            current_run_queue::<NoPreemptIrqSave>().migrate_current(migration_task);

            assert!(
                cpumask.get(axhal::percpu::this_cpu_id()),
                "Migration failed"
            );
        }
        true
    }
}

/// Current task gives up the CPU time voluntarily, and switches to another
/// ready task.
pub fn yield_now() {
    current_run_queue::<NoPreemptIrqSave>().yield_current()
}

/// Current task is going to sleep for the given duration.
///
/// If the feature `irq` is not enabled, it uses busy-wait instead.
pub fn sleep(dur: core::time::Duration) {
    sleep_until(axhal::time::wall_time() + dur);
}

/// Current task is going to sleep, it will be woken up at the given deadline.
///
/// If the feature `irq` is not enabled, it uses busy-wait instead.
pub fn sleep_until(deadline: axhal::time::TimeValue) {
    #[cfg(feature = "irq")]
    current_run_queue::<NoPreemptIrqSave>().sleep_until(deadline);
    #[cfg(not(feature = "irq"))]
    axhal::time::busy_wait_until(deadline);
}

/// Exits the current task.
pub fn exit(exit_code: i32) -> ! {
    current_run_queue::<NoPreemptIrqSave>().exit_current(exit_code)
}

#[cfg(all(target_arch = "riscv64", feature = "irq"))]
static POLL_IN_IDLE: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// Select polling instead of WFI while a zero CPU-idle-latency request is active.
#[cfg(all(target_arch = "riscv64", feature = "irq"))]
pub fn set_idle_polling(enabled: bool) {
    POLL_IN_IDLE.store(enabled, Ordering::Release);
}

/// The idle task routine.
///
/// It runs an infinite loop that keeps calling [`yield_now()`].
pub fn run_idle() -> ! {
    loop {
        // RISC-V WFI wakes on an individually enabled pending interrupt even
        // with SIE clear. Keep the final run-queue check atomic with WFI: a
        // timer interrupt consumed in between would leave a ready task asleep
        // until the following timer tick. Each task restores its own IRQ state
        // when the scheduler switches back to it.
        #[cfg(all(target_arch = "riscv64", feature = "irq"))]
        let _irq = kernel_guard::IrqSave::new();
        yield_now();
        #[cfg(all(target_arch = "riscv64", feature = "irq"))]
        if POLL_IN_IDLE.load(Ordering::Acquire) {
            // Let timer and device interrupts run before sampling the queue
            // again. The normal WFI path keeps the IRQ guard through WFI.
            drop(_irq);
            core::hint::spin_loop();
            continue;
        }
        debug!("idle task: waiting for IRQs...");
        #[cfg(feature = "irq")]
        axhal::asm::wait_for_irqs();
    }
}
