//! Linux leases on regular-file open descriptions. The inode lock serializes
//! admission of a new open with a lease owner's compatibility check.
use alloc::vec::Vec;
use axerrno::{AxError, AxResult};
use core::sync::atomic::{AtomicUsize, Ordering};
use core::time::Duration;

pub const SET: usize = 1024;
pub const GET: usize = 1025;
pub const SETSIG: usize = 10;
pub const GETSIG: usize = 11;
pub const READ: usize = 0;
pub const WRITE: usize = 1;
pub const UNLOCK: usize = 2;
pub const BREAK_SECONDS: u64 = 45;

static CHANGE: AtomicUsize = AtomicUsize::new(0);
static WAIT: axtask::WaitQueue = axtask::WaitQueue::new();

pub fn generation() -> usize {
    CHANGE.load(Ordering::Acquire)
}

pub fn wake() {
    CHANGE.fetch_add(1, Ordering::Release);
    WAIT.notify_all(false);
}

pub fn wait(generation: usize) -> AxResult {
    crate::syscall::wait_for_io(&WAIT, &CHANGE, generation)
}

pub struct Notice {
    holder: usize,
    fd: usize,
    signal: usize,
}

impl Notice {
    pub fn send(self) {
        if self.signal == 0 {
            crate::task::send_signal_to(self.holder, crate::task::SIGIO);
        } else {
            // Native siginfo's poll union contains si_band and then si_fd.
            // POLL_MSG uses readable, normal-read and message notification bits.
            let info = crate::cred::SigInfo::new(self.signal as i32, 3, self.fd, 0x441, 0);
            crate::task::send_signal_info_to(self.holder, self.signal, Some(info));
        }
    }
}

struct Lease {
    description: usize,
    signal: usize,
    holder: usize,
    fd: usize,
    mode: usize,
    // During a break GET reports the target; the held mode still excludes
    // conflicting opens until the owner complies or the grace period expires.
    pending: Option<(usize, Duration)>,
}

#[derive(Default)]
pub struct Leases(Vec<Lease>);

impl Leases {
    fn expire(&mut self) {
        if self.0.is_empty() {
            return;
        }
        let now = axhal::time::monotonic_time();
        self.0.retain_mut(|lease| {
            if let Some((target, deadline)) = lease.pending {
                if now >= deadline {
                    lease.mode = target;
                    lease.pending = None;
                }
            }
            lease.mode != UNLOCK
        });
    }

    pub fn set_signal(&mut self, id: usize, signal: usize) {
        if let Some(lease) = self.0.iter_mut().find(|l| l.description == id) {
            lease.signal = signal;
        }
    }

    pub fn remove(&mut self, id: usize) -> bool {
        let old = self.0.len();
        self.0.retain(|lease| lease.description != id);
        self.0.len() != old
    }

    pub fn get(&mut self, id: usize) -> usize {
        self.expire();
        self.0
            .iter()
            .find(|l| l.description == id)
            .map_or(UNLOCK, |l| l.pending.map_or(l.mode, |(target, _)| target))
    }

    pub fn set(
        &mut self,
        id: usize,
        signal: usize,
        holder: usize,
        fd: usize,
        mode: usize,
    ) -> AxResult {
        self.expire();
        if mode == UNLOCK {
            if !self.remove(id) {
                return Err(AxError::WouldBlock);
            }
        } else if let Some(lease) = self.0.iter_mut().find(|l| l.description == id) {
            lease.mode = mode;
            if lease.pending.is_some_and(|(target, _)| target == mode) {
                lease.pending = None;
            }
        } else {
            self.0.try_reserve(1).map_err(|_| AxError::NoMemory)?;
            self.0.push(Lease {
                description: id,
                signal,
                holder,
                fd,
                mode,
                pending: None,
            });
        }
        wake();
        Ok(())
    }

    pub fn break_for_open(&mut self, write: bool) -> (bool, Vec<Notice>) {
        self.expire();
        let mut blocked = false;
        let mut notices = Vec::new();
        for lease in &mut self.0 {
            if !write && lease.mode == READ {
                continue;
            }
            blocked = true;
            let target = if write { UNLOCK } else { READ };
            if lease
                .pending
                .is_some_and(|(old, _)| old == target || old == UNLOCK)
            {
                continue;
            }
            let deadline = axhal::time::monotonic_time() + Duration::from_secs(BREAK_SECONDS);
            lease.pending = Some((target, deadline));
            notices.push(Notice {
                holder: lease.holder,
                fd: lease.fd,
                signal: lease.signal,
            });
        }
        (blocked, notices)
    }
}
