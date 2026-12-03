//! Level-triggered and one-shot descriptor events, with edge tracking for pipes and sockets.

extern crate alloc;

use alloc::{
    collections::BTreeMap,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::fmt;

use axerrno::{AxError, AxResult, LinuxError};
use axsync::Mutex;

use crate::net::{self, Socket, SocketPoll};
use crate::process::{EventFdObj, FdEntry, FdKind, MemPipe, SignalFdObj, TimerFdObj};

// A graph can contain five epoll instances on one path. Serialize topology
// changes and walks so concurrent opposite ADDs cannot both succeed, and
// readers never descend along an edge that has just reversed direction.
const MAX_NESTS: usize = 5;
static NESTING: Mutex<()> = Mutex::new(());

const MAX_REGISTRATIONS: usize = crate::process::MAX_FD;
const EPOLLERR: u32 = SocketPoll::ERROR;
pub(crate) const EPOLLONESHOT: u32 = 1 << 30;
pub(crate) const EPOLLET: u32 = 1 << 31;
const TRIGGER_FLAGS: u32 = EPOLLET | EPOLLONESHOT;

#[derive(Default, Clone)]
struct DeliveryState {
    level: u32,
    epochs: Option<[u64; 3]>,
    pending: u32,
    disabled: bool,
}

pub(crate) enum EpollTarget {
    Nested(Arc<Epoll>),
    Socket(Arc<Socket>),
    Other(OpenDescriptor),
}

pub(crate) struct OpenDescriptor {
    identity: Arc<axstd::sync::Mutex<u64>>,
    readiness: DescriptorReadiness,
}

impl EpollTarget {
    pub(crate) fn tracks_edges(&self) -> bool {
        match self {
            Self::Socket(_) | Self::Nested(_) => true,
            Self::Other(d) => matches!(&d.readiness, DescriptorReadiness::PipeRead(_)
                | DescriptorReadiness::PipeWrite(_) | DescriptorReadiness::PipeReadWrite(_)
                | DescriptorReadiness::SocketPair { .. } | DescriptorReadiness::EventFd(_)),
        }
    }

    pub(crate) fn descriptor(entry: &FdEntry) -> AxResult<Self> {
        let readiness = match &entry.kind {
            FdKind::PipeRead(pipe) => DescriptorReadiness::PipeRead(Arc::downgrade(pipe)),
            FdKind::PipeWrite(pipe) => DescriptorReadiness::PipeWrite(Arc::downgrade(pipe)),
            FdKind::PipeReadWrite(pipe) => DescriptorReadiness::PipeReadWrite(Arc::downgrade(pipe)),
            FdKind::SocketPair { rx, tx } => DescriptorReadiness::SocketPair {
                rx: Arc::downgrade(rx),
                tx: Arc::downgrade(tx),
            },
            FdKind::EventFd(event) => DescriptorReadiness::EventFd(Arc::downgrade(event)),
            FdKind::TimerFd(timer) => DescriptorReadiness::TimerFd(Arc::downgrade(timer)),
            FdKind::SignalFd(signal) => DescriptorReadiness::SignalFd(Arc::downgrade(signal)),
            FdKind::Stdin
            | FdKind::Stdout
            | FdKind::StdErr
            | FdKind::Char(_)
            | FdKind::Block(_) => DescriptorReadiness::Device(entry.kind.clone()),
            FdKind::SpecialPath | FdKind::File | FdKind::Dir | FdKind::Epoll(_) => {
                return Err(LinuxError::EPERM.into());
            }
        };
        Ok(Self::Other(OpenDescriptor {
            identity: Arc::clone(&entry.offset),
            readiness,
        }))
    }
}

#[derive(Clone)]
enum DescriptorReadiness {
    Device(FdKind),
    PipeRead(Weak<MemPipe>),
    PipeWrite(Weak<MemPipe>),
    PipeReadWrite(Weak<MemPipe>),
    SocketPair {
        rx: Weak<MemPipe>,
        tx: Weak<MemPipe>,
    },
    EventFd(Weak<EventFdObj>),
    TimerFd(Weak<TimerFdObj>),
    SignalFd(Weak<SignalFdObj>),
}

impl DescriptorReadiness {
    fn upgrade(&self) -> Option<FdKind> {
        Some(match self {
            Self::Device(kind) => kind.clone(),
            Self::PipeRead(pipe) => FdKind::PipeRead(pipe.upgrade()?),
            Self::PipeWrite(pipe) => FdKind::PipeWrite(pipe.upgrade()?),
            Self::PipeReadWrite(pipe) => FdKind::PipeReadWrite(pipe.upgrade()?),
            Self::SocketPair { rx, tx } => FdKind::SocketPair {
                rx: rx.upgrade()?,
                tx: tx.upgrade()?,
            },
            Self::EventFd(event) => FdKind::EventFd(event.upgrade()?),
            Self::TimerFd(timer) => FdKind::TimerFd(timer.upgrade()?),
            Self::SignalFd(signal) => FdKind::SignalFd(signal.upgrade()?),
        })
    }
}

#[derive(Clone)]
enum RegisteredTarget {
    Nested(Weak<Epoll>),
    Socket(Weak<Socket>),
    Other {
        identity: Weak<axstd::sync::Mutex<u64>>,
        readiness: DescriptorReadiness,
    },
}

impl RegisteredTarget {
    fn new(target: &EpollTarget) -> Self {
        match target {
            EpollTarget::Nested(epoll) => Self::Nested(Arc::downgrade(epoll)),
            EpollTarget::Socket(socket) => Self::Socket(Arc::downgrade(socket)),
            EpollTarget::Other(descriptor) => Self::Other {
                identity: Arc::downgrade(&descriptor.identity),
                readiness: descriptor.readiness.clone(),
            },
        }
    }

    fn matches(&self, target: &EpollTarget) -> bool {
        match (self, target) {
            (Self::Nested(registered), EpollTarget::Nested(epoll)) => registered.as_ptr() == Arc::as_ptr(epoll),
            (Self::Socket(registered), EpollTarget::Socket(socket)) => {
                registered.as_ptr() == Arc::as_ptr(socket)
            }
            (Self::Other { identity, .. }, EpollTarget::Other(descriptor)) => {
                identity.as_ptr() == Arc::as_ptr(&descriptor.identity)
            }
            _ => false,
        }
    }

    fn is_alive(&self) -> bool {
        match self {
            Self::Nested(epoll) => epoll.strong_count() != 0,
            Self::Socket(socket) => socket.strong_count() != 0,
            Self::Other { identity, .. } => identity.strong_count() != 0,
        }
    }
}

#[derive(Clone)]
struct Registration {
    fd: usize,
    target: RegisteredTarget,
    events: u32,
    data: u64,
    /// Insertion order survives modifications and deletion of other entries.
    id: u64,
    revision: u64,
    delivery: DeliveryState,
}

impl Registration {
    fn matches(&self, fd: usize, target: &EpollTarget) -> bool {
        self.fd == fd && self.target.matches(target)
    }

    fn observe(&mut self, sample: &ReadySample) -> bool {
        let delivery = &mut self.delivery;
        delivery.pending &= sample.events;
        let mut edges = sample.events & !delivery.level;
        if let Some(epochs) = sample.epochs {
            if let Some(previous) = delivery.epochs.replace(epochs) {
                if epochs[2] != previous[2] {
                    edges |= sample.events;
                } else {
                    if epochs[0] != previous[0] { edges |= sample.events & SocketPoll::READ; }
                    if epochs[1] != previous[1] { edges |= sample.events & SocketPoll::WRITE; }
                }
            }
        }
        if self.events & EPOLLET != 0 {
            delivery.pending |= edges;
        } else if self.events & EPOLLONESHOT != 0 {
            delivery.pending |= sample.events;
        }
        delivery.level = sample.events;
        edges != 0
    }

    fn ready_events(&self) -> u32 {
        if self.events & TRIGGER_FLAGS != 0 && self.delivery.pending == 0 {
            0
        } else {
            // The trigger decides when to report; the current state supplies the mask.
            self.delivery.level
        }
    }

    fn finish_delivery(&mut self, events: u32) {
        self.delivery.pending &= !events;
        if self.events & EPOLLONESHOT != 0 {
            self.delivery.disabled = true;
        }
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
    events: u32,
    epochs: Option<[u64; 3]>,
}

struct Registrations {
    entries: Vec<Registration>,
    serial: u64,
    last_delivered: u64,
    ready_epoch: u64,
}

impl Registrations {
    fn discard_dead_targets(&mut self) {
        self.entries.retain(|entry| entry.target.is_alive());
    }

    fn next_serial(&mut self) -> AxResult<u64> {
        let next = self
            .serial
            .checked_add(1)
            .ok_or(AxError::from(LinuxError::EOVERFLOW))?;
        self.serial = next;
        Ok(next)
    }

    fn position(&self, fd: usize, target: &EpollTarget) -> Option<usize> {
        self.entries
            .iter()
            .position(|entry| entry.matches(fd, target))
    }
}

type EventCopy<'a> = dyn FnMut(usize, &ReadyEvent) -> AxResult<()> + 'a;

struct ScanContext<'a> {
    poll_other: &'a mut dyn FnMut(&FdKind, u32) -> u32,
    sampled: BTreeMap<usize, (usize, u64)>,
    // A last socket reference may call into the NIC from Drop.
    retired_sockets: Vec<Socket>,
}

pub struct Epoll {
    scan: Mutex<()>,
    // Reverse edges support depth checks when attaching below an existing chain.
    parents: Mutex<Vec<(Weak<Epoll>, usize)>>,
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
            scan: Mutex::new(()),
            parents: Mutex::new(Vec::new()),
            registrations: Mutex::new(Registrations {
                entries: Vec::new(),
                serial: 0,
                last_delivered: 0,
                ready_epoch: 0,
            }),
        }
    }

    fn depth(&self, upwards: bool, forbidden: *const Self, memo: &mut BTreeMap<usize, usize>)
        -> AxResult<usize>
    {
        if core::ptr::eq(self, forbidden) { return Err(LinuxError::ELOOP.into()); }
        let key = self as *const Self as usize;
        if let Some(&depth) = memo.get(&key) { return Ok(depth); }
        let adjacent: Vec<_> = if upwards {
            self.parents.lock().iter().filter_map(|(parent, _)| parent.upgrade()).collect()
        } else {
            self.registrations.lock().entries.iter().filter_map(|entry| match &entry.target {
                RegisteredTarget::Nested(child) => child.upgrade(),
                _ => None,
            }).collect()
        };
        let mut depth = 1;
        for other in adjacent {
            depth = depth.max(1 + other.depth(upwards, forbidden, memo)?);
        }
        memo.insert(key, depth);
        Ok(depth)
    }

    pub(crate) fn add(
        self: &Arc<Self>,
        fd: usize,
        target: &EpollTarget,
        events: u32,
        data: u64,
    ) -> AxResult<()> {
        let nested = match target { EpollTarget::Nested(epoll) => Some(epoll), _ => None };
        let _topology = nested.map(|_| NESTING.lock());
        if let Some(child) = nested {
            if self.registrations.lock().position(fd, target).is_some() {
                return Err(AxError::AlreadyExists);
            }
            let below = child.depth(false, Arc::as_ptr(self), &mut BTreeMap::new())?;
            let above = self.depth(true, core::ptr::null(), &mut BTreeMap::new())?;
            if above + below > MAX_NESTS { return Err(AxError::InvalidInput); }
        }
        let mut registrations = self.registrations.lock();
        registrations.discard_dead_targets();
        if registrations.position(fd, target).is_some() {
            return Err(AxError::AlreadyExists);
        }
        if registrations.entries.len() >= MAX_REGISTRATIONS {
            return Err(AxError::from(LinuxError::ENOSPC));
        }

        let id = registrations.next_serial()?;
        registrations.entries.push(Registration {
            fd,
            target: RegisteredTarget::new(target),
            events,
            data,
            id,
            revision: id,
            delivery: DeliveryState::default(),
        });
        drop(registrations);
        if let Some(child) = nested {
            let mut parents = child.parents.lock();
            parents.retain(|(parent, _)| parent.strong_count() != 0);
            parents.push((Arc::downgrade(self), fd));
        }
        Ok(())
    }

    pub(crate) fn modify(
        &self,
        fd: usize,
        target: &EpollTarget,
        events: u32,
        data: u64,
    ) -> AxResult<()> {
        let mut registrations = self.registrations.lock();
        let index = registrations
            .position(fd, target)
            .ok_or(AxError::NotFound)?;
        let revision = registrations.next_serial()?;
        let entry = &mut registrations.entries[index];
        entry.events = events;
        entry.data = data;
        entry.revision = revision;
        entry.delivery = DeliveryState::default();
        Ok(())
    }

    pub(crate) fn delete(&self, fd: usize, target: &EpollTarget) -> AxResult<()> {
        let nested = match target { EpollTarget::Nested(epoll) => Some(epoll), _ => None };
        let _topology = nested.map(|_| NESTING.lock());
        let mut registrations = self.registrations.lock();
        let index = registrations
            .position(fd, target)
            .ok_or(AxError::NotFound)?;
        registrations.entries.remove(index);
        drop(registrations);
        if let Some(child) = nested {
            child.parents.lock().retain(|(p, n)| p.strong_count() != 0
                && !(*n == fd && core::ptr::eq(p.as_ptr(), self)));
        }
        Ok(())
    }

    /// Sample readiness, then consume it only after that event reaches userspace.
    pub(crate) fn deliver_ready(
        &self,
        max: usize,
        mut poll_other: impl FnMut(&FdKind, u32) -> u32,
        mut copy: impl FnMut(usize, &ReadyEvent) -> AxResult<()>,
    ) -> AxResult<usize> {
        if max == 0 { return Err(AxError::InvalidInput); }
        self.scan_top(max, &mut poll_other, Some(&mut copy)).map(|(count, _)| count)
    }

    pub(crate) fn readable(&self, mut poll_other: impl FnMut(&FdKind, u32) -> u32) -> bool {
        self.scan_top(1, &mut poll_other, None).is_ok_and(|(count, _)| count != 0)
    }

    fn snapshot(&self) -> Vec<Registration> {
        let mut registrations = self.registrations.lock();
        registrations.discard_dead_targets();
        registrations.entries.iter().filter(|entry| !entry.delivery.disabled).cloned().collect()
    }

    fn scan_top(&self, max: usize, poll_other: &mut dyn FnMut(&FdKind, u32) -> u32,
        copy: Option<&mut EventCopy<'_>>,
    ) -> AxResult<(usize, u64)> {
        let mut ctx = ScanContext { poll_other, sampled: BTreeMap::new(), retired_sockets: Vec::new() };
        {
            let _scan = self.scan.lock();
            let snapshot = self.snapshot();
            if !snapshot.iter().any(|e| matches!(e.target, RegisteredTarget::Nested(_))) {
                return self.sample(snapshot, max, copy, &mut ctx);
            }
        }
        // Drop the local lock before taking the topology lock. Nested scans
        // then acquire instance locks only from parent to child in a fixed DAG.
        let _topology = NESTING.lock();
        self.scan_nested(max, copy, &mut ctx)
    }

    fn scan_nested(&self, max: usize, copy: Option<&mut EventCopy<'_>>, ctx: &mut ScanContext<'_>)
        -> AxResult<(usize, u64)>
    {
        let _scan = self.scan.lock();
        self.sample(self.snapshot(), max, copy, ctx)
    }

    /// Peek updates observed transitions without consuming an edge, disabling
    /// one-shot, or moving the delivery cursor of the inner epoll.
    fn sample(&self, snapshot: Vec<Registration>, max: usize, mut copy: Option<&mut EventCopy<'_>>,
        ctx: &mut ScanContext<'_>,
    ) -> AxResult<(usize, u64)> {
        let needs_network = snapshot.iter().any(|e| matches!(e.target, RegisteredTarget::Socket(_)));
        let network_available = !needs_network || net::poll_interfaces().is_ok();
        // Do not hold the registry while sampling socket or descriptor readiness.
        let samples: Vec<_> = snapshot
            .into_iter()
            .filter_map(|entry| {
                let requested = entry.events & !TRIGGER_FLAGS;
                let (events, epochs) = match &entry.target {
                    RegisteredTarget::Nested(child) => {
                        let child = child.upgrade()?;
                        let key = Arc::as_ptr(&child) as usize;
                        let (ready, epoch) = if let Some(&cached) = ctx.sampled.get(&key) { cached } else {
                            let value = child.scan_nested(1, None, ctx).ok()?;
                            ctx.sampled.insert(key, value);
                            value
                        };
                        (if ready == 0 { 0 } else { requested & SocketPoll::READ }, Some([epoch, 0, 0]))
                    }
                    RegisteredTarget::Socket(socket) => {
                        let socket = socket.upgrade()?;
                        let readiness = if !network_available {
                            Some((EPOLLERR, None))
                        } else if entry.events & EPOLLET != 0 || copy.is_none() {
                            match socket.epoll_sample(requested) {
                                Ok(sample) => sample.map(|(events, epochs)| (events, Some(epochs))),
                                Err(_) => Some((EPOLLERR, None)),
                            }
                        } else {
                            Some((
                                socket
                                    .poll()
                                    .map_or(EPOLLERR, |state| state.events(requested)),
                                None,
                            ))
                        };
                        if let Some(socket) = Arc::into_inner(socket) {
                            ctx.retired_sockets.push(socket);
                            return None;
                        }
                        readiness?
                    }
                    RegisteredTarget::Other { readiness: DescriptorReadiness::EventFd(event), .. } => {
                        let (ready, epochs) = crate::syscall::eventfd_sample(event.upgrade()?.as_ref(), requested);
                        (ready, Some(epochs))
                    }
                    RegisteredTarget::Other { readiness, .. } => {
                        use core::sync::atomic::Ordering::Acquire;
                        let kind = readiness.upgrade()?;
                        let epochs = match &kind {
                                FdKind::PipeRead(p) | FdKind::PipeWrite(p) | FdKind::PipeReadWrite(p) =>
                                    Some([p.read_generation.load(Acquire) as u64,
                                          p.write_generation.load(Acquire) as u64, 0]),
                                FdKind::SocketPair { rx, tx } =>
                                    Some([rx.read_generation.load(Acquire) as u64,
                                          tx.write_generation.load(Acquire) as u64, 0]),
                                _ => None,
                        };
                        ((ctx.poll_other)(&kind, requested), epochs)
                    }
                };
                Some(ReadySample {
                    id: entry.id,
                    revision: entry.revision,
                    events,
                    epochs,
                })
            })
            .collect();

        // Merge every coherent sample before applying max or copying to user
        // space. Only entries sampled in this scan may be delivered.
        let mut registrations = self.registrations.lock();
        registrations.discard_dead_targets();
        let mut new_edge = false;
        let candidates: Vec<_> = samples
            .into_iter()
            .filter_map(|sample| {
                let index = registrations
                    .entries
                    .binary_search_by_key(&sample.id, |entry| entry.id)
                    .ok()?;
                let entry = &mut registrations.entries[index];
                if entry.revision != sample.revision || entry.delivery.disabled {
                    return None;
                }
                new_edge |= entry.observe(&sample);
                let events = entry.ready_events();
                (events != 0).then_some((index, events))
            })
            .collect();

        if new_edge {
            registrations.ready_epoch = registrations.ready_epoch.wrapping_add(1);
        }
        let epoch = registrations.ready_epoch;
        let Some(copy) = copy.as_mut() else {
            return Ok((candidates.len().min(max), epoch));
        };
        // Keep writeback and trigger consumption in the same registry lock.
        let split = candidates.partition_point(|&(index, _)| {
            registrations.entries[index].id <= registrations.last_delivered
        });
        let mut delivered = 0;
        for &(index, events) in candidates[split..].iter().chain(&candidates[..split]) {
            let entry = &mut registrations.entries[index];
            let event = ReadyEvent {
                events,
                data: entry.data,
            };
            if let Err(error) = copy(delivered, &event) {
                return if delivered == 0 {
                    Err(error)
                } else {
                    Ok((delivered, epoch))
                };
            }
            let id = entry.id;
            entry.finish_delivery(events);
            registrations.last_delivered = id;
            delivered += 1;
            if delivered == max {
                break;
            }
        }
        Ok((delivered, epoch))
    }
}
