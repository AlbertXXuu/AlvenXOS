//! 中断注册表与每源计数（`/proc/interrupts` 的数据源）。
//!
//! 中断的"注册"有两个层次，本模块只管第二层：
//!
//! 1. **硬件层**：`axplat::irq::register` 给平台中断控制器挂处理函数（ArceOS
//!    自己用它接时钟中断与 IPI），`crate::plic` 负责 RISC-V 的 enable/claim/
//!    complete；
//! 2. **可观测层**：本模块记下"哪个中断号叫什么名字、各触发多少次"，让
//!    `/proc/interrupts` 有东西可报。少了这一层，中断是否真的在跑只能靠
//!    往处理函数里塞 `println!`。
//!
//! 中断处理路径只碰 [`COUNTS`] 里的原子变量（[`bump`]/[`bump_timer`]），
//! 名字表只在注册与读取 `/proc` 时加锁 —— 在中断里抢锁是内核里最容易
//! 写出死锁的地方，这里刻意避开。

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use axsync::Mutex;

/// 计数槽上限。
///
/// QEMU `virt` 的 PLIC 有 1024 个源，但真正用到的只有个位数；256 个槽既
/// 够用又不会让静态数组太占地方。超出的中断号只登记名字、不计数
/// （[`bump`] 直接丢弃），而不是让内核 panic。
const MAX_TRACKED: usize = 256;

/// 每个中断号的触发次数。
static COUNTS: [AtomicU64; MAX_TRACKED] = [const { AtomicU64::new(0) }; MAX_TRACKED];

/// 已注册的中断（中断号 → 名字）。
struct Slot {
    irq: usize,
    name: &'static str,
}

static SLOTS: Mutex<Vec<Slot>> = Mutex::new(Vec::new());

/// 时钟中断计数。
///
/// 单独放一个原子变量而不是复用 `COUNTS[TIMER_IRQ]`：时钟中断在每个 trap
/// 返回路径上都要记一次，值得省掉一次索引与边界检查。
static TIMER_COUNT: AtomicU64 = AtomicU64::new(0);

/// 收到但没有任何处理函数的中断（PLIC 里 enabled 却没 register）。
static UNHANDLED: AtomicU64 = AtomicU64::new(0);

/// 登记 `irq` 的名字（重复登记时覆盖名字，保留计数）。
pub fn register(irq: usize, name: &'static str) {
    let mut slots = SLOTS.lock();
    if let Some(slot) = slots.iter_mut().find(|s| s.irq == irq) {
        slot.name = name;
    } else {
        slots.push(Slot { irq, name });
    }
}

/// 注销 `irq` 的名字（计数保留，便于事后分析）。
#[allow(dead_code)] // `crate::irq` 目前只在启动时注册一次
pub fn unregister(irq: usize) {
    SLOTS.lock().retain(|s| s.irq != irq);
}

/// 中断处理函数里调用：给 `irq` 的计数加一。
///
/// 有外部中断控制器（`has_external_irq`）时由 `crate::irq::handle_external`
/// 调用；LoongArch 还没有外部中断源（只使能了时钟线），所以那边编译时它是
/// 死代码。
#[cfg_attr(not(has_external_irq), allow(dead_code))]
pub fn bump(irq: usize) {
    if let Some(slot) = COUNTS.get(irq) {
        slot.fetch_add(1, Ordering::Relaxed);
    }
}

/// 时钟中断处理里调用。
pub fn bump_timer() {
    TIMER_COUNT.fetch_add(1, Ordering::Relaxed);
}

/// 没有处理函数就被交付的中断。
#[cfg_attr(not(has_external_irq), allow(dead_code))]
pub fn bump_unhandled() {
    UNHANDLED.fetch_add(1, Ordering::Relaxed);
}

/// `irq` 的触发次数。
pub fn count(irq: usize) -> u64 {
    COUNTS.get(irq).map(|c| c.load(Ordering::Relaxed)).unwrap_or(0)
}

/// 时钟中断次数。
pub fn timer_count() -> u64 {
    TIMER_COUNT.load(Ordering::Relaxed)
}

/// 平台的时钟中断号（`axconfig` 里按板子配置）。
pub fn timer_irq() -> usize {
    axconfig::devices::TIMER_IRQ
}

/// 中断表快照：`(irq, name, count)`，时钟中断排第一，其余按中断号排序。
pub fn snapshot() -> Vec<(usize, &'static str, u64)> {
    let slots = SLOTS.lock();
    let mut rows = Vec::with_capacity(slots.len() + 1);
    rows.push((timer_irq(), "timer", timer_count()));
    for slot in slots.iter() {
        if slot.irq == timer_irq() {
            continue; // 时钟中断由 `TIMER_COUNT` 单独计数
        }
        rows.push((slot.irq, slot.name, count(slot.irq)));
    }
    rows.sort_by_key(|row| row.0);
    // `timer_irq()` 在 RISC-V 上带着 `1 << 63` 的"本地中断"编码位，排序会把
    // 时钟中断推到表尾；搬回表头，与 Linux 的 `LOC:` 位置一致。
    if let Some(pos) = rows.iter().position(|row| row.0 == timer_irq()) {
        let timer = rows.remove(pos);
        rows.insert(0, timer);
    }
    rows
}

/// 渲染 `/proc/interrupts`。
///
/// 格式与 Linux 一致（单核所以只有一列 `CPU0`）：
///
/// ```text
///            CPU0
/// LOC:         12  timer
///  10:          0  uart0
/// ERR:          0
/// MIS:          0
/// ```
///
/// 时钟中断写成 `LOC:` 而不是一个数字：它是本地定时器，不是一条可以被
/// enable 的外设线（RISC-V 的 `TIMER_IRQ` 还带着 `1 << 63` 的"本地"编码位，
/// 直接打印会是一个 19 位数，既难看又会误导读者以为是 PLIC 源）。
pub fn proc_interrupts() -> String {
    let rows = snapshot();
    let mut out = String::from("           CPU0\n");
    if let Some(row) = rows.iter().find(|row| row.0 == timer_irq()) {
        out.push_str(&format!("LOC: {:>10}  {}\n", row.2, row.1));
    }
    for (irq, name, count) in rows.iter() {
        if *irq == timer_irq() {
            continue;
        }
        out.push_str(&format!("{irq:>4}: {count:>10}  {name}\n"));
    }
    out.push_str(&format!("ERR: {:>10}\n", 0));
    out.push_str(&format!("MIS: {:>10}\n", UNHANDLED.load(Ordering::Relaxed)));
    out
}
