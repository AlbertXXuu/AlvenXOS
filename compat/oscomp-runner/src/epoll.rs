//! Bounded level-triggered readiness for network sockets.

extern crate alloc;

use alloc::{sync::{Arc, Weak}, vec::Vec};
use core::fmt;

use axerrno::{AxError, AxResult, LinuxError};
use axsync::Mutex;

use crate::net::{self, Socket, SocketPoll};

const MAX_REGISTRATIONS: usize = crate::process::MAX_FD;
const EPOLLERR: u32 = SocketPoll::ERROR;

#[derive(Clone)]
struct Registration {
    fd: usize,
    socket: Weak<Socket>,
    events: u32,
    data: u64,
    /// Insertion order survives modifications and deletion of other entries.
    id: u64,
    revision: u64,
}

impl Registration {
    fn matches(&self, fd: usize, socket: &Arc<Socket>) -> bool {
        self.fd == fd && self.socket.as_ptr() == Arc::as_ptr(socket)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct ReadyEvent {
    pub(crate) events: u32,
    pub(crate) data: u64,
}

struct ReadySample {
    id: u64,
    revision: u64,
    event: ReadyEvent,
}

struct Registrations {
    entries: Vec<Registration>,
    serial: u64,
    last_delivered: u64,
}

impl Registrations {
    fn discard_dead_sockets(&mut self) {
        self.entries.retain(|entry| entry.socket.strong_count() != 0);
    }

    fn next_serial(&mut self) -> AxResult<u64> {
        let next = self.serial.checked_add(1).ok_or(AxError::from(LinuxError::EOVERFLOW))?;
        self.serial = next;
        Ok(next)
    }

    fn position(&self, fd: usize, socket: &Arc<Socket>) -> Option<usize> {
        self.entries.iter().position(|entry| entry.matches(fd, socket))
    }
}

pub struct Epoll {
    registrations: Mutex<Registrations>,
}

impl fmt::Debug for Epoll {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Epoll")
    }
}

impl Epoll {
    pub(crate) fn new() -> Self {
        Self {
            registrations: Mutex::new(Registrations {
                entries: Vec::new(),
                serial: 0,
                last_delivered: 0,
            }),
        }
    }

    pub(crate) fn add(
        &self,
        fd: usize,
        socket: &Arc<Socket>,
        events: u32,
        data: u64,
    ) -> AxResult<()> {
        let mut registrations = self.registrations.lock();
        registrations.discard_dead_sockets();
        if registrations.position(fd, socket).is_some() {
            return Err(AxError::AlreadyExists);
        }
        if registrations.entries.len() >= MAX_REGISTRATIONS {
            return Err(AxError::from(LinuxError::ENOSPC));
        }

        let id = registrations.next_serial()?;
        registrations.entries.push(Registration {
            fd,
            socket: Arc::downgrade(socket),
            events,
            data,
            id,
            revision: id,
        });
        Ok(())
    }

    pub(crate) fn modify(
        &self,
        fd: usize,
        socket: &Arc<Socket>,
        events: u32,
        data: u64,
    ) -> AxResult<()> {
        let mut registrations = self.registrations.lock();
        let index = registrations.position(fd, socket).ok_or(AxError::NotFound)?;
        let revision = registrations.next_serial()?;
        let entry = &mut registrations.entries[index];
        entry.events = events;
        entry.data = data;
        entry.revision = revision;
        Ok(())
    }

    pub(crate) fn delete(&self, fd: usize, socket: &Arc<Socket>) -> AxResult<()> {
        let mut registrations = self.registrations.lock();
        let index = registrations.position(fd, socket).ok_or(AxError::NotFound)?;
        registrations.entries.remove(index);
        Ok(())
    }

    pub(crate) fn collect_ready(&self, max: usize) -> AxResult<Vec<ReadyEvent>> {
        if max == 0 {
            return Err(AxError::InvalidInput);
        }
        let snapshot = {
            let mut registrations = self.registrations.lock();
            registrations.discard_dead_sockets();
            registrations.entries.clone()
        };
        if snapshot.is_empty() {
            return Ok(Vec::new());
        }

        // Keep only weak registrations in the snapshot. The short-lived strong
        // reference protects each socket during its poll, then gets dropped
        // before the registry is locked again.
        let network_available = net::poll_interfaces().is_ok();
        let samples: Vec<_> = snapshot.into_iter().filter_map(|entry| {
            let socket = entry.socket.upgrade()?;
            let events = if network_available {
                socket.poll().map_or(EPOLLERR, |state| state.events(entry.events))
            } else {
                EPOLLERR
            };
            (events != 0).then_some(ReadySample {
                id: entry.id,
                revision: entry.revision,
                event: ReadyEvent { events, data: entry.data },
            })
        }).collect();

        // A concurrent wait shares this cursor. Choose from the latest cursor
        // and discard samples invalidated by MOD, DEL or the last socket close.
        let mut registrations = self.registrations.lock();
        registrations.discard_dead_sockets();
        let split = samples.partition_point(|sample| sample.id <= registrations.last_delivered);
        let mut ready = Vec::with_capacity(max.min(samples.len()));
        for sample in samples[split..].iter().chain(samples[..split].iter()) {
            let Ok(index) = registrations.entries.binary_search_by_key(&sample.id, |entry| entry.id) else {
                continue;
            };
            if registrations.entries[index].revision != sample.revision {
                continue;
            }

            ready.push(sample.event);
            registrations.last_delivered = sample.id;
            if ready.len() == max {
                break;
            }
        }
        Ok(ready)
    }
}
