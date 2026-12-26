//! RISC-V userspace CPU latency constraints, owned by open file descriptions.

use alloc::collections::BTreeMap;
use core::sync::atomic::{AtomicI32, Ordering};

use axerrno::{AxError, AxResult, LinuxError};
use axsync::Mutex;

use super::chardev::{CharDevice, CharNode};

const DEFAULT_LATENCY_US: i32 = 2_000_000;
pub const MODE: u32 = 0o600;
pub const MAX_WRITE_INPUT: usize = 34;

pub static NODE: CharNode = CharNode {
    name: "cpu_dma_latency",
    path: "/dev/cpu_dma_latency",
    major: 10,
    minor: 125,
    driver: &CpuLatency,
};

struct CpuLatency;

impl CharDevice for CpuLatency {
    fn name(&self) -> &'static str {
        "cpu_dma_latency"
    }

    fn read(&self, _: &mut [u8]) -> AxResult<usize> {
        Err(AxError::InvalidInput)
    }

    fn write(&self, _: &[u8]) -> AxResult<usize> {
        Err(AxError::InvalidInput)
    }
}

pub fn is_node(node: &CharNode) -> bool {
    node.rdev() == NODE.rdev()
}

static TARGETS: Mutex<BTreeMap<i32, usize>> = Mutex::new(BTreeMap::new());

fn effective(targets: &BTreeMap<i32, usize>) -> i32 {
    targets.keys().next().copied().unwrap_or(DEFAULT_LATENCY_US)
}

pub fn effective_target() -> i32 {
    effective(&TARGETS.lock())
}

fn remove_target(targets: &mut BTreeMap<i32, usize>, target: i32) {
    let count = targets.get_mut(&target).expect("live CPU latency request");
    *count -= 1;
    if *count == 0 {
        targets.remove(&target);
    }
}

#[derive(Debug)]
pub(crate) struct Request {
    // The aggregate lock serializes updates of this request across dup aliases.
    target: AtomicI32,
}

impl Request {
    pub fn new() -> Self {
        let mut targets = TARGETS.lock();
        *targets.entry(DEFAULT_LATENCY_US).or_default() += 1;
        axtask::set_idle_polling(effective(&targets) == 0);
        Self {
            target: AtomicI32::new(DEFAULT_LATENCY_US),
        }
    }

    pub fn write(&self, data: &[u8]) -> AxResult<()> {
        let value = match data.try_into() {
            Ok(binary) => i32::from_ne_bytes(binary),
            Err(_) => parse_legacy_hex(data)?,
        };
        // Linux accepts the write but leaves the request alone for values
        // below its -1 reset sentinel.
        if value < -1 {
            return Ok(());
        }

        let new = if value == -1 { DEFAULT_LATENCY_US } else { value };
        let mut targets = TARGETS.lock();
        let previous = self.target.swap(new, Ordering::Relaxed);
        if new != previous {
            remove_target(&mut targets, previous);
            *targets.entry(new).or_default() += 1;
            axtask::set_idle_polling(effective(&targets) == 0);
        }
        Ok(())
    }
}

impl Drop for Request {
    fn drop(&mut self) {
        let mut targets = TARGETS.lock();
        remove_target(&mut targets, *self.target.get_mut());
        axtask::set_idle_polling(effective(&targets) == 0);
    }
}

fn parse_legacy_hex(data: &[u8]) -> AxResult<i32> {
    let end = data.iter().position(|&byte| byte == 0).unwrap_or(data.len());
    let input = core::str::from_utf8(&data[..end]).map_err(|_| AxError::InvalidInput)?;
    let input = input.strip_suffix('\n').unwrap_or(input);
    let negative = input.starts_with('-');
    let digits = input.strip_prefix('+').or_else(|| input.strip_prefix('-')).unwrap_or(input);
    let digits = digits.strip_prefix("0x").or_else(|| digits.strip_prefix("0X")).unwrap_or(digits);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(AxError::InvalidInput);
    }
    let range = || AxError::from(LinuxError::ERANGE);
    let magnitude = i64::from(u32::from_str_radix(digits, 16).map_err(|_| range())?);
    let signed = if negative { -magnitude } else { magnitude };
    i32::try_from(signed).map_err(|_| range())
}
