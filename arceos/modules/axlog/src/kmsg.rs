//! Bounded record storage for reads through the Linux syslog ABI.
use core::fmt::{self, Write};
use kspin::SpinNoIrq;
use log::{Level, Record};

const RECORDS: usize = 64;
const RECORD_BYTES: usize = 512;
pub const CAPACITY: usize = RECORDS * RECORD_BYTES;

#[derive(Clone, Copy)]
struct Line {
    bytes: [u8; RECORD_BYTES],
    len: usize,
}

impl Write for Line {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        // Leave one byte for the record terminator.
        let n = s.len().min(RECORD_BYTES - 1 - self.len);
        self.bytes[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}

struct Ring {
    lines: [Line; RECORDS],
    next: u64,
    cleared: u64,
}

static LOG: SpinNoIrq<Ring> = SpinNoIrq::new(Ring {
    lines: [Line {
        bytes: [0; RECORD_BYTES],
        len: 0,
    }; RECORDS],
    next: 0,
    cleared: 0,
});

pub(super) fn append(record: &Record<'_>) {
    let priority = match record.level() {
        Level::Error => 3,
        Level::Warn => 4,
        Level::Info => 6,
        Level::Debug | Level::Trace => 7,
    };
    let mut line = Line {
        bytes: [0; RECORD_BYTES],
        len: 0,
    };
    let _ = write!(line, "<{}>{}: {}", priority, record.target(), record.args());
    line.bytes[line.len] = b'\n';
    line.len += 1;
    let mut log = LOG.lock();
    let slot = log.next as usize % RECORDS;
    log.lines[slot] = line;
    log.next += 1;
}

/// Copy the newest complete records that fit. The cursor permits callers to
/// acknowledge a clear only after the copy to userspace has succeeded.
pub fn snapshot(out: &mut [u8]) -> (usize, u64) {
    let log = LOG.lock();
    let oldest = log.cleared.max(log.next.saturating_sub(RECORDS as u64));
    let mut first = log.next;
    let mut size = 0;
    while first > oldest {
        let len = log.lines[(first - 1) as usize % RECORDS].len;
        if size + len > out.len() {
            break;
        }
        size += len;
        first -= 1;
    }
    let mut pos = 0;
    for seq in first..log.next {
        let line = &log.lines[seq as usize % RECORDS];
        out[pos..pos + line.len].copy_from_slice(&line.bytes[..line.len]);
        pos += line.len;
    }
    (pos, log.next)
}

pub fn clear_until(end: u64) {
    let mut log = LOG.lock();
    log.cleared = log.cleared.max(end.min(log.next));
}
