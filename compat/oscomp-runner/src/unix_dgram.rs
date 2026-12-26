//! Message queues for the two directions of a connected Unix datagram pair.
use alloc::{collections::VecDeque, vec::Vec};
use axerrno::{AxError, AxResult, LinuxError};
use axstd::sync::Mutex;
use core::sync::atomic::Ordering;

use crate::process::{MemPipe, O_NONBLOCK};
use crate::syscall::wait_for_io;

#[derive(Default)]
struct Queue {
    packets: VecDeque<Vec<u8>>,
    charged: usize,
    disconnected: bool,
    read_shutdown: bool,
    write_shutdown: bool,
    send_limit: Option<usize>,
    receive_limit: Option<usize>,
}

/// Each queued datagram consumes a descriptor even when the payload is empty.
#[derive(Default)]
pub struct Datagrams(Mutex<Queue>);

const OVERHEAD: usize = core::mem::size_of::<Vec<u8>>();

impl Datagrams {
    pub fn next_len(&self) -> Option<usize> {
        self.0.lock().packets.front().map(Vec::len)
    }

    pub fn writable(&self, capacity: usize) -> bool {
        let queue = self.0.lock();
        queue.charged + OVERHEAD < queue.send_limit.unwrap_or(capacity)
    }

    pub fn local_shutdown(&self, read: bool) -> bool {
        let queue = self.0.lock();
        if read {
            queue.read_shutdown
        } else {
            queue.write_shutdown
        }
    }

    pub fn shutdown(&self, pipe: &MemPipe, read: bool) {
        let mut queue = self.0.lock();
        if read {
            queue.read_shutdown = true;
        } else {
            queue.write_shutdown = true;
        }
        drop(queue);
        pipe.notify_readers();
        pipe.notify_writers();
    }

    pub fn buffer_size(&self, default: usize, receive: bool) -> usize {
        let queue = self.0.lock();
        if receive {
            queue.receive_limit
        } else {
            queue.send_limit
        }
        .unwrap_or(default)
    }

    pub fn set_buffer_size(&self, pipe: &MemPipe, value: i32, receive: bool) {
        // Socket buffer requests include payload only. Like Linux, report and
        // budget twice the requested size, including per-message bookkeeping.
        let minimum = if receive { 2304 } else { 4608 };
        let size = (value as u32 as usize)
            .min(1024 * 1024)
            .saturating_mul(2)
            .max(minimum);
        let mut queue = self.0.lock();
        if receive {
            queue.receive_limit = Some(size);
        } else {
            queue.send_limit = Some(size);
        }
        drop(queue);
        pipe.notify_writers();
    }

    pub fn check_send_len(&self, default: usize, len: usize) -> AxResult<()> {
        if len > self.buffer_size(default, false).saturating_sub(OVERHEAD) {
            Err(LinuxError::EMSGSIZE.into())
        } else {
            Ok(())
        }
    }

    pub fn send(&self, pipe: &MemPipe, flags: u32, data: &[u8]) -> AxResult<usize> {
        let charge = data
            .len()
            .checked_add(OVERHEAD)
            .ok_or(LinuxError::EMSGSIZE)?;
        loop {
            let generation = pipe.write_generation.load(Ordering::Acquire);
            let mut queue = self.0.lock();
            let capacity = queue.send_limit.unwrap_or(pipe.capacity());
            if charge > capacity {
                return Err(LinuxError::EMSGSIZE.into());
            }
            if queue.read_shutdown || queue.write_shutdown {
                return Err(AxError::BrokenPipe);
            }
            if pipe.readers.load(Ordering::Acquire) == 0 {
                let gone = core::mem::replace(&mut queue.disconnected, true);
                return Err(if gone {
                    LinuxError::ENOTCONN
                } else {
                    LinuxError::ECONNREFUSED
                }
                .into());
            }
            if charge <= capacity.saturating_sub(queue.charged) {
                let mut packet = Vec::new();
                packet
                    .try_reserve_exact(data.len())
                    .map_err(|_| AxError::NoMemory)?;
                queue
                    .packets
                    .try_reserve(1)
                    .map_err(|_| AxError::NoMemory)?;
                packet.extend_from_slice(data);
                queue.packets.push_back(packet);
                queue.charged += charge;
                drop(queue);
                pipe.notify_readers();
                return Ok(data.len());
            }
            drop(queue);
            if flags & O_NONBLOCK != 0 {
                return Err(AxError::WouldBlock);
            }
            wait_for_io(&pipe.write_wait, &pipe.write_generation, generation)?;
        }
    }

    pub fn receive(
        &self,
        pipe: &MemPipe,
        flags: u32,
        limit: usize,
        peek: bool,
    ) -> AxResult<(Vec<u8>, usize)> {
        loop {
            let generation = pipe.read_generation.load(Ordering::Acquire);
            let mut queue = self.0.lock();
            if let Some(first) = queue.packets.front() {
                let len = first.len();
                if peek {
                    let n = len.min(limit);
                    let mut copy = Vec::new();
                    copy.try_reserve_exact(n).map_err(|_| AxError::NoMemory)?;
                    copy.extend_from_slice(&first[..n]);
                    return Ok((copy, len));
                }
                let mut packet = queue.packets.pop_front().unwrap();
                queue.charged -= len + OVERHEAD;
                packet.truncate(limit);
                drop(queue);
                pipe.notify_writers();
                return Ok((packet, len));
            }
            if queue.read_shutdown && flags & O_NONBLOCK == 0 {
                return Ok((Vec::new(), 0));
            }
            drop(queue);
            if flags & O_NONBLOCK != 0 {
                return Err(AxError::WouldBlock);
            }
            wait_for_io(&pipe.read_wait, &pipe.read_generation, generation)?;
        }
    }
}
