use alloc::{boxed::Box, collections::VecDeque, vec::Vec};
use core::ops::DerefMut;

use axerrno::{AxError, AxResult, ax_err};
use axsync::Mutex;
use smoltcp::iface::{SocketHandle, SocketSet};
use smoltcp::socket::tcp::{self, State};
use smoltcp::wire::{IpAddress, IpEndpoint, IpListenEndpoint};

use super::{LISTEN_QUEUE_SIZE, SOCKET_SET, SocketSetWrapper};

const PORT_NUM: usize = 65536;

struct ListenTableEntry {
    listen_endpoint: IpListenEndpoint,
    syn_queue: VecDeque<SocketHandle>,
}

impl ListenTableEntry {
    pub fn new(listen_endpoint: IpListenEndpoint) -> Self {
        Self {
            listen_endpoint,
            syn_queue: VecDeque::with_capacity(LISTEN_QUEUE_SIZE),
        }
    }

    #[inline]
    fn can_accept(&self, dst: IpAddress) -> bool {
        match self.listen_endpoint.addr {
            Some(addr) => addr == dst,
            None => true,
        }
    }
}

impl Drop for ListenTableEntry {
    fn drop(&mut self) {
        for &handle in &self.syn_queue {
            SOCKET_SET.remove(handle);
        }
    }
}

pub struct ListenTable {
    tcp: Box<[Mutex<Option<Box<ListenTableEntry>>>]>,
}

impl ListenTable {
    pub fn new() -> Self {
        let tcp = unsafe {
            let mut buf = Box::new_uninit_slice(PORT_NUM);
            for i in 0..PORT_NUM {
                buf[i].write(Mutex::new(None));
            }
            buf.assume_init()
        };
        Self { tcp }
    }

    pub fn can_listen(&self, port: u16) -> bool {
        self.tcp[port as usize].lock().is_none()
    }

    pub fn listen(&self, listen_endpoint: IpListenEndpoint) -> AxResult {
        let port = listen_endpoint.port;
        assert_ne!(port, 0);
        let mut entry = self.tcp[port as usize].lock();
        if entry.is_none() {
            *entry = Some(Box::new(ListenTableEntry::new(listen_endpoint)));
            Ok(())
        } else {
            ax_err!(AddrInUse, "socket listen() failed")
        }
    }

    pub fn unlisten(&self, port: u16) {
        debug!("TCP socket unlisten on {}", port);
        *self.tcp[port as usize].lock() = None;
    }

    pub fn can_accept(&self, port: u16) -> AxResult<bool> {
        // Note: `is_connected` takes the *socket-set* lock, and `poll()` takes
        // that lock before it ever reaches this port's lock. Asking for it while
        // holding the port lock would therefore deadlock as soon as a SYN for
        // this port is being snooped on another CPU; emptying the queue first
        // (and putting it back afterwards) breaks that cycle.
        let queued = self.take_queue(port)?;
        let any = queued.iter().any(|&handle| is_connected(handle));
        self.restore_queue(port, queued);
        Ok(any)
    }

    pub fn accept(&self, port: u16) -> AxResult<(SocketHandle, (IpEndpoint, IpEndpoint))> {
        let queued = self.take_queue(port)?;
        let mut pending = Vec::new();
        let mut accepted: Option<(SocketHandle, (IpEndpoint, IpEndpoint))> = None;
        for handle in queued {
            if accepted.is_some() || !is_connected(handle) {
                // Already found a connection (or this one is still in the
                // handshake): it stays queued.
                pending.push(handle);
            } else if let Some(addr_tuple) = get_addr_tuple(handle) {
                accepted = Some((handle, addr_tuple));
            } else {
                // The connection died before anybody accepted it (peer reset,
                // interface went down); drop the socket instead of keeping a
                // corpse in the queue forever.
                SOCKET_SET.remove(handle);
            }
        }
        self.restore_queue(port, pending);
        accepted.ok_or(AxError::WouldBlock) // wait for a connection
    }

    /// Empty the SYN queue of `port` and hand the handles to the caller.
    ///
    /// The caller examines them *without* holding the port lock, because that
    /// examination needs the socket-set lock, which the packet path acquires in
    /// the opposite order.
    fn take_queue(&self, port: u16) -> AxResult<Vec<SocketHandle>> {
        let mut slot = self.tcp[port as usize].lock();
        match slot.as_mut() {
            Some(entry) => Ok(core::mem::take(&mut entry.syn_queue).into_iter().collect()),
            None => ax_err!(InvalidInput, "socket accept() failed: not listen"),
        }
    }

    /// Put handles that were not handed out back at the front of the queue, in
    /// their original order; anything queued in the meantime stays behind them.
    fn restore_queue(&self, port: u16, handles: Vec<SocketHandle>) {
        let mut orphaned = Vec::new();
        {
            let mut slot = self.tcp[port as usize].lock();
            match slot.as_mut() {
                Some(entry) => {
                    for handle in handles.into_iter().rev() {
                        entry.syn_queue.push_front(handle);
                    }
                }
                // The socket stopped listening while the queue was out: nobody
                // will ever accept these.
                None => orphaned = handles,
            }
        }
        for handle in orphaned {
            SOCKET_SET.remove(handle);
        }
    }

    pub fn incoming_tcp_packet(
        &self,
        src: IpEndpoint,
        dst: IpEndpoint,
        sockets: &mut SocketSet<'_>,
    ) {
        if let Some(entry) = self.tcp[dst.port as usize].lock().deref_mut() {
            if !entry.can_accept(dst.addr) {
                // not listening on this address
                return;
            }
            if entry.syn_queue.len() >= LISTEN_QUEUE_SIZE {
                // SYN queue is full, drop the packet
                warn!("SYN queue overflow!");
                return;
            }
            // A retransmitted SYN (the peer has not seen our SYN-ACK yet) must
            // continue on the socket that is already queued for that peer --
            // creating another one would let `accept()` hand out two sockets for
            // one connection, and the extra socket would keep re-answering the
            // handshake forever.
            //
            // The lookups go through the borrowed `sockets` (not `SOCKET_SET`)
            // on purpose: the caller is inside `InterfaceWrapper::poll`, which
            // already holds the socket-set lock.
            let duplicated = entry.syn_queue.iter().any(|&handle| {
                sockets.get::<tcp::Socket>(handle).remote_endpoint() == Some(src)
            });
            if duplicated {
                trace!("duplicate SYN from {}, ignored", src);
                return;
            }
            let mut socket = SocketSetWrapper::new_tcp_socket();
            if socket.listen(entry.listen_endpoint).is_ok() {
                let handle = sockets.add(socket);
                debug!(
                    "TCP socket {}: prepare for connection {} -> {}",
                    handle, src, entry.listen_endpoint
                );
                entry.syn_queue.push_back(handle);
            }
        }
    }
}

fn is_connected(handle: SocketHandle) -> bool {
    SOCKET_SET.with_socket::<tcp::Socket, _, _>(handle, |socket| {
        !matches!(socket.state(), State::Listen | State::SynReceived)
    })
}

/// The `(local, remote)` endpoint pair of a queued socket, or `None` if the
/// connection has already been torn down and no longer reports endpoints.
fn get_addr_tuple(handle: SocketHandle) -> Option<(IpEndpoint, IpEndpoint)> {
    SOCKET_SET.with_socket::<tcp::Socket, _, _>(handle, |socket| {
        Some((
            socket.local_endpoint()?,
            socket.remote_endpoint()?,
        ))
    })
}
