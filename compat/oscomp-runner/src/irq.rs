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

use axsync::Mutex;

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

    uart::init();
    if register(uart::IRQ, "uart0", uart::handle) {
        crate::plic::enable(uart::IRQ, 1);
        axlog::info!("UART0 receive interrupt enabled (PLIC source {})", uart::IRQ);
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

/// Takes already-received console bytes, returning how many were copied.
///
/// Returns 0 when no input is buffered; callers treat that as "nothing to
/// read right now" (the historical behaviour of the runner's stdin).
pub fn read_stdin(out: &mut [u8]) -> usize {
    uart::try_read(out)
}

/// NS16550A-compatible UART0 driver (receive path only).
pub mod uart {
    use super::*;
    use core::ptr::{read_volatile, write_volatile};

    use axhal::mem::{pa, phys_to_virt};

    /// PLIC interrupt source of UART0 on QEMU `virt`.
    pub const IRQ: usize = 10;

    const BASE: usize = 0x1000_0000;

    // Register offsets (byte access, 16550 DLAB = 0).
    const RBR: usize = 0; // receive buffer (read)
    const IER: usize = 1; // interrupt enable
    const FCR: usize = 2; // FIFO control (write-only)
    const LSR: usize = 5; // line status

    const LSR_DATA_READY: u8 = 0x01;
    const IER_RX_AVAILABLE: u8 = 0x01;
    /// Enable the FIFOs and clear both queues.
    const FCR_ENABLE_AND_CLEAR: u8 = 0x07;

    #[inline]
    fn reg(offset: usize) -> *mut u8 {
        phys_to_virt(pa!(BASE + offset)).as_usize() as *mut u8
    }

    #[inline]
    fn read(offset: usize) -> u8 {
        unsafe { read_volatile(reg(offset)) }
    }

    #[inline]
    fn write(offset: usize, value: u8) {
        unsafe { write_volatile(reg(offset), value) }
    }

    /// Fixed-capacity receive ring.
    ///
    /// A fixed array (instead of `VecDeque`) keeps the interrupt path free of
    /// allocations: the allocator takes a global lock, and taking it from an
    /// interrupt handler is exactly the kind of thing that deadlocks a kernel.
    struct RxRing {
        buf: [u8; 256],
        head: usize,
        tail: usize,
    }

    impl RxRing {
        const fn new() -> Self {
            Self {
                buf: [0; 256],
                head: 0,
                tail: 0,
            }
        }

        fn push(&mut self, byte: u8) {
            let next = (self.head + 1) % self.buf.len();
            if next != self.tail {
                self.buf[self.head] = byte;
                self.head = next;
            }
            // Full: drop the newest byte. Losing console input is preferable
            // to unbounded growth when nothing reads it.
        }

        fn pop(&mut self) -> Option<u8> {
            if self.head == self.tail {
                return None;
            }
            let byte = self.buf[self.tail];
            self.tail = (self.tail + 1) % self.buf.len();
            Some(byte)
        }
    }

    /// Bytes received by the interrupt handler and not yet consumed.
    ///
    /// `axsync::Mutex` is a `SpinNoIrq` lock in this configuration: it
    /// disables interrupts while held, so a reader can never be preempted by
    /// (and deadlock with) the UART handler.
    static RX_RING: Mutex<RxRing> = Mutex::new(RxRing::new());

    /// Prepares the receive path and unmasks the RX interrupt in the UART.
    pub fn init() {
        // Enable the 16-byte FIFOs and reset both queues, so a burst of
        // keystrokes does not overflow a one-byte holding register.
        write(FCR, FCR_ENABLE_AND_CLEAR);
        // Discard anything the firmware left in the FIFO: SBI owns the
        // transmit side, but received bytes are ours to consume.
        while read(LSR) & LSR_DATA_READY != 0 {
            let _ = read(RBR);
        }
        // Only RX. Enabling THRE ("transmit holding empty") would trap on
        // every single byte written through SBI.
        write(IER, IER_RX_AVAILABLE);
    }

    /// UART0 interrupt handler: drains the receive FIFO into [`RX_RING`].
    ///
    /// Reading `RBR` until `LSR.DR == 0` is what clears the level-triggered
    /// RX interrupt; returning with data still queued would immediately
    /// re-enter this handler.
    pub fn handle() {
        let mut ring = RX_RING.lock();
        while read(LSR) & LSR_DATA_READY != 0 {
            ring.push(read(RBR));
        }
    }

    /// Copies buffered input bytes into `out`, returning the number copied.
    pub fn try_read(out: &mut [u8]) -> usize {
        let mut ring = RX_RING.lock();
        let mut n = 0;
        while n < out.len() {
            match ring.pop() {
                Some(byte) => {
                    out[n] = byte;
                    n += 1;
                }
                None => break,
            }
        }
        n
    }
}

