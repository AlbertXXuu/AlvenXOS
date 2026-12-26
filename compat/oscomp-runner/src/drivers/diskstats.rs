//! Request and timing accounting for the runner's block layer.
use alloc::string::String;
use axstd::sync::Mutex;

#[derive(Clone, Copy)]
pub(super) enum Operation {
    Read,
    Write,
    Flush,
}

#[derive(Clone, Copy)]
struct Counts {
    completed: u64,
    bytes: u64,
    nanos: u64,
}

pub(super) struct DiskStats(Mutex<Stats>);

#[derive(Clone, Copy)]
struct Stats {
    ops: [Counts; 3],
    active: u64,
    stamp: u64,
    busy: u64,
    weighted: u64,
}

fn now() -> u64 {
    axhal::time::monotonic_time().as_nanos() as u64
}

impl Stats {
    fn advance(&mut self, now: u64) {
        let elapsed = now.saturating_sub(self.stamp);
        if self.active > 0 {
            self.busy = self.busy.saturating_add(elapsed);
            self.weighted = self
                .weighted
                .saturating_add(elapsed.saturating_mul(self.active));
        }
        self.stamp = now;
    }
}

impl DiskStats {
    pub(super) const fn new() -> Self {
        Self(Mutex::new(Stats {
            ops: [Counts {
                completed: 0,
                bytes: 0,
                nanos: 0,
            }; 3],
            active: 0,
            stamp: 0,
            busy: 0,
            weighted: 0,
        }))
    }

    pub(super) fn start(&self) -> u64 {
        let mut s = self.0.lock();
        let t = now();
        s.advance(t);
        s.active += 1;
        t
    }

    pub(super) fn finish(&self, started: u64, op: Operation, transferred: usize) {
        let mut s = self.0.lock();
        let t = now();
        s.advance(t);
        s.active -= 1;
        let c = &mut s.ops[op as usize];
        c.completed += 1;
        c.bytes = c.bytes.saturating_add(transferred as u64);
        c.nanos = c.nanos.saturating_add(t.saturating_sub(started));
    }

    pub(super) fn render(&self) -> String {
        let s = {
            let mut locked = self.0.lock();
            locked.advance(now());
            *locked
        };
        let [r, w, f] = s.ops;
        const MS: u64 = 1_000_000;
        alloc::format!(
            "{} 0 {} {} {} 0 {} {} {} {} {} 0 0 0 0 {} {}\n",
            r.completed,
            r.bytes / 512,
            r.nanos / MS,
            w.completed,
            w.bytes / 512,
            w.nanos / MS,
            s.active,
            s.busy / MS,
            s.weighted / MS,
            f.completed,
            f.nanos / MS
        )
    }
}
