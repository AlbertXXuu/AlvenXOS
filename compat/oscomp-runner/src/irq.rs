//! External interrupt dispatch and the UART0 receive path.
//!
//! `trap_handler()` / `trap_from_kernel()` call [`handle_external`] whenever
//! `scause == IRQ_S_EXTERNAL`.  The handler asks the PLIC which source fired
//! ([`crate::plic::claim`]), runs the registered handler, and signals
//! end-of-interrupt ([`crate::plic::complete`]) — the claim/complete pair is
//! what keeps a level-triggered source from either being lost or turning
//! into an interrupt storm.
//!
//! Today the only registered source is UART0 (PLIC source 10).  Its handler
//! drains the 16550 receive FIFO into a small ring buffer that `read(0, ...)`
//! consumes.  Output still goes through SBI, which is why only the RX
//! interrupt is unmasked: enabling THRE would make the S-mode core take a
//! trap on every transmitted byte.

use core::sync::atomic::{AtomicUsize, Ordering};

use crate::uart_rx;

pub use uart_rx::{read_stdin, stdin_ready};

const UART_SOURCE: usize = 10;

/// Per-source handlers, indexed by PLIC interrupt number.
///
/// `0` means "unregistered".  A plain `fn` pointer is enough because every
/// handler is a leaf routine that must not block.
static HANDLERS: [AtomicUsize; crate::plic::MAX_IRQS] =
    [const { AtomicUsize::new(0) }; crate::plic::MAX_IRQS];

/// Registers `handler` for `irq`, replacing any previous handler.
///
/// `name` is what `/proc/interrupts` prints next to the counter (e.g. `uart0`);
/// registering the same `irq` twice keeps the newer name.
pub fn register(irq: usize, name: &'static str, handler: fn()) -> bool {
    if irq == 0 || irq >= crate::plic::MAX_IRQS {
        return false;
    }
    HANDLERS[irq].store(handler as usize, Ordering::Release);
    crate::drivers::irqstat::register(irq, name);
    true
}

/// Removes the handler of `irq`, if any.
#[allow(dead_code)] // symmetric counterpart of `register()`
pub fn unregister(irq: usize) {
    if irq > 0 && irq < crate::plic::MAX_IRQS {
        HANDLERS[irq].store(0, Ordering::Release);
        crate::drivers::irqstat::unregister(irq);
    }
}

/// Initializes the PLIC and the devices whose interrupt lines are used.
pub fn init() {
    crate::plic::init();

    // `axplat`'s `init_interrupt()` already sets `sie.SEIE`; do it again so
    // this module does not silently depend on that ordering.
    unsafe { riscv::register::sie::set_sext() };

    uart_rx::init();
    if register(UART_SOURCE, "uart0", uart_rx::handle) {
        crate::plic::enable(UART_SOURCE, 1);
        axlog::info!("UART0 receive interrupt enabled (PLIC source {UART_SOURCE})");
    }
}

/// Serves every external interrupt that is currently deliverable.
///
/// Several sources can be pending at once and one handler may unblock
/// another, so keep claiming until the PLIC reports "nothing left".  The loop
/// is bounded to defend against a source that is never completed.
pub fn handle_external() {
    for _ in 0..crate::plic::MAX_IRQS {
        let irq = crate::plic::claim();
        if irq == 0 {
            return;
        }
        let handler = HANDLERS[irq].load(Ordering::Acquire);
        // 计数放在处理器之前：即使处理器 panic（或将来改成可失败的），
        // `/proc/interrupts` 也已经记下"这个源确实触发过"。
        crate::drivers::irqstat::bump(irq);
        if handler != 0 {
            // SAFETY: only `register()` writes this table, and it only ever
            // stores the address of a `fn()` with the same signature.
            let handler: fn() = unsafe { core::mem::transmute(handler) };
            handler();
        } else {
            crate::drivers::irqstat::bump_unhandled();
            axlog::warn!("unhandled external IRQ {}", irq);
        }
        // Must happen even for unhandled sources, otherwise the gateway stays
        // blocked and the interrupt is re-delivered forever.
        crate::plic::complete(irq);
    }
    axlog::warn!("external IRQ loop hit MAX_IRQS, giving up");
}
