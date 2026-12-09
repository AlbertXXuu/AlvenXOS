//! Receive path for the byte-addressed NS16550A UART0 on QEMU virt.

use core::ptr::{read_volatile, write_volatile};

use axhal::mem::{pa, phys_to_virt};
use axsync::spin::SpinNoIrq;

const RBR: usize = 0; // receive buffer (read)
const IER: usize = 1; // interrupt enable
const FCR: usize = 2; // FIFO control (write-only)
const LSR: usize = 5; // line status
const LSR_DATA_READY: u8 = 0x01;
const IER_RX_AVAILABLE: u8 = 0x01;
const FCR_ENABLE_AND_CLEAR: u8 = 0x07;

fn reg(offset: usize) -> *mut u8 {
    phys_to_virt(pa!(axconfig::devices::UART_PADDR + offset)).as_mut_ptr()
}

fn read(offset: usize) -> u8 {
    unsafe { read_volatile(reg(offset)) }
}

fn write(offset: usize, value: u8) {
    unsafe { write_volatile(reg(offset), value) }
}

/// Fixed storage keeps the interrupt handler free of allocations.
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
        // Full: drop the newest byte.
        if next != self.tail {
            self.buf[self.head] = byte;
            self.head = next;
        }
    }

    fn is_empty(&self) -> bool {
        self.head == self.tail
    }

    fn pop(&mut self) -> Option<u8> {
        if self.is_empty() {
            return None;
        }
        let byte = self.buf[self.tail];
        self.tail = (self.tail + 1) % self.buf.len();
        Some(byte)
    }
}

// A reader cannot be interrupted by the UART handler while holding this lock.
static RX_RING: SpinNoIrq<RxRing> = SpinNoIrq::new(RxRing::new());

pub fn init() {
    write(FCR, FCR_ENABLE_AND_CLEAR);
    while read(LSR) & LSR_DATA_READY != 0 {
        let _ = read(RBR);
    }
    // Only RX generates interrupts. The platform console owns transmit.
    write(IER, IER_RX_AVAILABLE);
}

pub fn handle() {
    let mut ring = RX_RING.lock();
    while read(LSR) & LSR_DATA_READY != 0 {
        ring.push(read(RBR));
    }
}

pub fn stdin_ready() -> bool {
    !RX_RING.lock().is_empty()
}

pub fn read_stdin(out: &mut [u8]) -> usize {
    let mut ring = RX_RING.lock();
    let mut count = 0;
    for slot in out {
        let Some(byte) = ring.pop() else { break };
        *slot = byte;
        count += 1;
    }
    count
}
