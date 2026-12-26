//! Read the goldfish real-time clock on the RISC-V virt board.
use super::chardev::{CharDevice, CharNode};
use axerrno::{AxError, AxResult};
use axhal::mem::{pa, phys_to_virt};
use chrono::{Datelike, Timelike};

pub const RTC_RD_TIME: usize = 0x8024_7009;
pub static NODE: CharNode = CharNode {
    name: "rtc0",
    path: "/dev/rtc0",
    major: 254,
    minor: 0,
    driver: &Clock,
};

struct Clock;

impl CharDevice for Clock {
    fn name(&self) -> &'static str {
        "rtc"
    }
    fn description(&self) -> &'static str {
        "goldfish real-time clock"
    }
    // A read(2) on an RTC is an interrupt event interface, distinct from RTC_RD_TIME.
    fn read(&self, _: &mut [u8]) -> AxResult<usize> {
        Err(AxError::Unsupported)
    }
    fn write(&self, _: &[u8]) -> AxResult<usize> {
        Err(AxError::InvalidInput)
    }
    fn ready(&self) -> (bool, bool) {
        (false, false)
    }
}

pub fn read_time() -> AxResult<[u8; 36]> {
    let regs = phys_to_virt(pa!(axconfig::devices::RTC_PADDR)).as_usize() as *const u32;
    // Reading TIME_LOW latches TIME_HIGH. These registers are in the platform
    // MMIO map and contain nanoseconds since the Unix epoch.
    static LATCH: spin::Mutex<()> = spin::Mutex::new(());
    let ns = {
        let _guard = LATCH.lock();
        let low = unsafe { regs.read_volatile() };
        let high = unsafe { regs.add(1).read_volatile() };
        ((high as u64) << 32) | low as u64
    };
    let t = chrono::DateTime::from_timestamp((ns / 1_000_000_000) as i64, 0)
        .ok_or(AxError::InvalidInput)?;
    let fields = [
        t.second() as i32,
        t.minute() as i32,
        t.hour() as i32,
        t.day() as i32,
        t.month0() as i32,
        t.year() - 1900,
        t.weekday().num_days_from_sunday() as i32,
        t.ordinal0() as i32,
        0,
    ];
    let mut out = [0; 36];
    for (word, value) in out.chunks_exact_mut(4).zip(fields) {
        word.copy_from_slice(&value.to_ne_bytes());
    }
    Ok(out)
}
