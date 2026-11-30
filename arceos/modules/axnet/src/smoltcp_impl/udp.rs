use alloc::collections::BTreeSet;
use core::net::SocketAddr;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use axerrno::{AxError, AxResult, ax_err, ax_err_type};
use axio::PollState;
use axsync::Mutex;
use spin::RwLock;

use smoltcp::iface::SocketHandle;
use smoltcp::socket::udp::{self, BindError, SendError, UdpMetadata};
use smoltcp::wire::{IpEndpoint, IpListenEndpoint};

use super::addr::{
    IPV4_LOOPBACK, UNSPECIFIED_ENDPOINT, endpoint_to_sockaddr, loopback_source,
    sockaddr_to_endpoint,
};
use super::{ETH0, SOCKET_SET, SocketSetWrapper};

static UDP_PORTS: Mutex<BTreeSet<u16>> = Mutex::new(BTreeSet::new());

/// A UDP socket that provides POSIX-like APIs.
pub struct UdpSocket {
    handle: SocketHandle,
    local_addr: RwLock<Option<IpEndpoint>>,
    peer_addr: RwLock<Option<IpEndpoint>>,
    nonblock: AtomicBool,
    read_epoch: AtomicU64,
    write_epoch: AtomicU64,
}

impl UdpSocket {
    /// Creates a new UDP socket.
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        let socket = SocketSetWrapper::new_udp_socket();
        let handle = SOCKET_SET.add(socket);
        Self {
            handle,
            local_addr: RwLock::new(None),
            peer_addr: RwLock::new(None),
            nonblock: AtomicBool::new(false),
            read_epoch: AtomicU64::new(0),
            write_epoch: AtomicU64::new(0),
        }
    }

    /// Returns the local address and port, or
    /// [`Err(NotConnected)`](AxError::NotConnected) if not connected.
    pub fn local_addr(&self) -> AxResult<SocketAddr> {
        let mut addr = self
            .local_addr
            .try_read()
            .and_then(|addr| *addr)
            .ok_or(AxError::NotConnected)?;
        if addr.addr.is_unspecified()
            && self
                .remote_endpoint()
                .is_ok_and(|peer| peer.addr == IPV4_LOOPBACK)
        {
            addr.addr = IPV4_LOOPBACK;
        }
        Ok(endpoint_to_sockaddr(addr))
    }

    /// Returns the remote address and port, or
    /// [`Err(NotConnected)`](AxError::NotConnected) if not connected.
    pub fn peer_addr(&self) -> AxResult<SocketAddr> {
        self.remote_endpoint().map(endpoint_to_sockaddr)
    }

    /// Returns whether this socket is in nonblocking mode.
    #[inline]
    pub fn is_nonblocking(&self) -> bool {
        self.nonblock.load(Ordering::Acquire)
    }

    /// Moves this UDP socket into or out of nonblocking mode.
    ///
    /// This will result in `recv`, `recv_from`, `send`, and `send_to`
    /// operations becoming nonblocking, i.e., immediately returning from their
    /// calls. If the IO operation is successful, `Ok` is returned and no
    /// further action is required. If the IO operation could not be completed
    /// and needs to be retried, an error with kind
    /// [`Err(WouldBlock)`](AxError::WouldBlock) is returned.
    #[inline]
    pub fn set_nonblocking(&self, nonblocking: bool) {
        self.nonblock.store(nonblocking, Ordering::Release);
    }

    /// Binds an unbound socket to the given address and port.
    ///
    /// It's must be called before [`send_to`](Self::send_to) and
    /// [`recv_from`](Self::recv_from).
    pub fn bind(&self, mut local_addr: SocketAddr) -> AxResult {
        let mut self_local_addr = self.local_addr.write();

        if self_local_addr.is_some() {
            return ax_err!(InvalidInput, "socket bind() failed: already bound");
        }

        let local_ip = sockaddr_to_endpoint(local_addr).addr;
        if !local_ip.is_unspecified() && !ETH0.iface.lock().has_ip_addr(local_ip) {
            return Err(AxError::NoSuchDevice);
        }
        let mut ports = UDP_PORTS.lock();
        if local_addr.port() == 0 {
            local_addr.set_port(get_ephemeral_port(&ports)?);
        }
        if ports.contains(&local_addr.port()) {
            return Err(AxError::AddrInUse);
        }

        let local_endpoint = sockaddr_to_endpoint(local_addr);
        let endpoint = IpListenEndpoint {
            addr: (!local_endpoint.addr.is_unspecified()).then_some(local_endpoint.addr),
            port: local_endpoint.port,
        };
        SOCKET_SET.with_socket_mut::<udp::Socket, _, _>(self.handle, |socket| {
            socket.bind(endpoint).or_else(|e| match e {
                BindError::InvalidState => ax_err!(AlreadyExists, "socket bind() failed"),
                BindError::Unaddressable => ax_err!(InvalidInput, "socket bind() failed"),
            })
        })?;

        ports.insert(local_endpoint.port);
        *self_local_addr = Some(local_endpoint);
        debug!("UDP socket {}: bound on {}", self.handle, endpoint);
        Ok(())
    }

    /// Sends data on the socket to the given address. On success, returns the
    /// number of bytes written.
    pub fn send_to(&self, buf: &[u8], remote_addr: SocketAddr) -> AxResult<usize> {
        if remote_addr.port() == 0 || remote_addr.ip().is_unspecified() {
            return ax_err!(InvalidInput, "socket send_to() failed: invalid address");
        }
        self.send_impl(buf, sockaddr_to_endpoint(remote_addr))
    }

    /// Receives a single datagram message on the socket. On success, returns
    /// the number of bytes read and the origin.
    pub fn recv_from(&self, buf: &mut [u8]) -> AxResult<(usize, SocketAddr)> {
        self.recv_impl(buf, false, false)
    }

    /// Receives a single datagram message on the socket, without removing it from
    /// the queue. On success, returns the number of bytes read and the origin.
    pub fn peek_from(&self, buf: &mut [u8]) -> AxResult<(usize, SocketAddr)> {
        self.recv_impl(buf, true, false)
    }

    /// Attempt one datagram receive or peek without changing blocking mode.
    pub fn try_recv_from(&self, buf: &mut [u8], peek: bool) -> AxResult<(usize, SocketAddr)> {
        self.recv_impl(buf, peek, true)
    }

    /// Connects this UDP socket to a remote address, allowing the `send` and
    /// `recv` to be used to send data and also applies filters to only receive
    /// data from the specified address.
    ///
    /// The local port will be generated automatically if the socket is not bound.
    /// It's must be called before [`send`](Self::send) and
    /// [`recv`](Self::recv).
    pub fn connect(&self, addr: SocketAddr) -> AxResult {
        if addr.port() == 0 || addr.ip().is_unspecified() {
            return Err(AxError::InvalidInput);
        }
        if self.local_addr.read().is_none() {
            // An alias may bind the socket before this operation obtains the lock.
            if let Err(error) = self.bind(endpoint_to_sockaddr(UNSPECIFIED_ENDPOINT)) {
                if self.local_addr.read().is_none() {
                    return Err(error);
                }
            }
        }

        let endpoint = sockaddr_to_endpoint(addr);
        // Peer changes and receive queue observations share the socket-set lock.
        SOCKET_SET.with_socket::<udp::Socket, _, _>(self.handle, |socket| {
            loopback_source(socket.endpoint().addr, endpoint.addr)?;
            let mut peer = self.peer_addr.write();
            let changed_peer = peer.is_some_and(|previous| previous != endpoint);
            *peer = Some(endpoint);
            if changed_peer {
                self.read_epoch.fetch_add(1, Ordering::Release);
            }
            Ok(())
        })?;
        debug!("UDP socket {}: connected to {}", self.handle, addr);
        Ok(())
    }

    /// Sends data on the socket to the remote address to which it is connected.
    pub fn send(&self, buf: &[u8]) -> AxResult<usize> {
        let remote_endpoint = self.remote_endpoint()?;
        self.send_impl(buf, remote_endpoint)
    }

    /// Receives a single datagram message on the socket from the remote address
    /// to which it is connected. On success, returns the number of bytes read.
    pub fn recv(&self, buf: &mut [u8]) -> AxResult<usize> {
        self.remote_endpoint()?;
        self.recv_impl(buf, false, false).map(|(len, _)| len)
    }

    /// Close the socket.
    pub fn shutdown(&self) -> AxResult {
        SOCKET_SET.with_socket_mut::<udp::Socket, _, _>(self.handle, |socket| {
            debug!("UDP socket {}: shutting down", self.handle);
            socket.close();
        });
        SOCKET_SET.poll_interfaces();
        Ok(())
    }

    /// Versions of read drain and write backpressure. UDP has no handshake epoch.
    pub fn readiness_epochs(&self) -> [u64; 3] {
        [
            self.read_epoch.load(Ordering::Acquire),
            self.write_epoch.load(Ordering::Acquire),
            0,
        ]
    }

    /// Whether the socket is readable or writable.
    pub fn poll(&self) -> AxResult<PollState> {
        if self.local_addr.read().is_none() {
            return Ok(PollState {
                readable: false,
                writable: false,
            });
        }
        SOCKET_SET.with_socket_mut::<udp::Socket, _, _>(self.handle, |socket| {
            let peer = *self.peer_addr.read();
            Self::discard_other_peers(socket, peer)?;
            Ok(PollState {
                readable: socket.can_recv(),
                writable: socket.can_send(),
            })
        })
    }
}

/// Private methods
impl UdpSocket {
    fn remote_endpoint(&self) -> AxResult<IpEndpoint> {
        match self.peer_addr.try_read() {
            Some(addr) => addr.ok_or(AxError::NotConnected),
            None => Err(AxError::NotConnected),
        }
    }

    fn send_impl(&self, buf: &[u8], remote_endpoint: IpEndpoint) -> AxResult<usize> {
        if self.local_addr.read().is_none() {
            return ax_err!(NotConnected, "socket send() failed");
        }

        self.block_on(false, || {
            SOCKET_SET.with_socket_mut::<udp::Socket, _, _>(self.handle, |socket| {
                let source = loopback_source(socket.endpoint().addr, remote_endpoint.addr)?;
                if socket.can_send() {
                    let metadata = UdpMetadata {
                        endpoint: remote_endpoint,
                        local_address: source,
                        meta: Default::default(),
                    };
                    socket.send_slice(buf, metadata).map_err(|e| match e {
                        SendError::BufferFull => AxError::WouldBlock,
                        SendError::Unaddressable => {
                            ax_err_type!(ConnectionRefused, "socket send() failed")
                        }
                    })?;
                    if !socket.can_send() {
                        self.write_epoch.fetch_add(1, Ordering::Release);
                    }
                    Ok(buf.len())
                } else {
                    self.write_epoch.fetch_add(1, Ordering::Release);
                    Err(AxError::WouldBlock)
                }
            })
        })
    }

    fn discard_other_peers(socket: &mut udp::Socket<'_>, peer: Option<IpEndpoint>) -> AxResult {
        let Some(peer) = peer else {
            return Ok(());
        };
        while socket.can_recv() {
            let (_, meta) = socket.peek()
                .map_err(|_| ax_err_type!(BadState, "socket recv() failed"))?;
            if meta.endpoint == peer {
                break;
            }
            socket.recv().map_err(|_| ax_err_type!(BadState, "socket recv() failed"))?;
        }
        Ok(())
    }

    fn recv_impl(
        &self,
        buf: &mut [u8],
        peek: bool,
        try_once: bool,
    ) -> AxResult<(usize, SocketAddr)> {
        if self.local_addr.read().is_none() {
            return ax_err!(NotConnected, "socket recv() failed");
        }

        self.block_on(try_once, || {
            SOCKET_SET.with_socket_mut::<udp::Socket, _, _>(self.handle, |socket| {
                let peer = *self.peer_addr.read();
                Self::discard_other_peers(socket, peer)?;
                if !socket.can_recv() {
                    return Err(AxError::WouldBlock);
                }

                let (payload, source) = if peek {
                    socket.peek().map(|(payload, meta)| (payload, meta.endpoint))
                } else {
                    socket.recv().map(|(payload, meta)| (payload, meta.endpoint))
                }
                .map_err(|_| ax_err_type!(BadState, "socket recv() failed"))?;
                let len = payload.len().min(buf.len());
                buf[..len].copy_from_slice(&payload[..len]);

                if !peek {
                    Self::discard_other_peers(socket, peer)?;
                    if !socket.can_recv() {
                        self.read_epoch.fetch_add(1, Ordering::Release);
                    }
                }
                Ok((len, endpoint_to_sockaddr(source)))
            })
        })
    }

    fn block_on<F, T>(&self, try_once: bool, mut f: F) -> AxResult<T>
    where
        F: FnMut() -> AxResult<T>,
    {
        if try_once || self.is_nonblocking() {
            SOCKET_SET.poll_interfaces();
            f()
        } else {
            loop {
                SOCKET_SET.poll_interfaces();
                match f() {
                    Ok(t) => return Ok(t),
                    Err(AxError::WouldBlock) => axtask::yield_now(),
                    Err(e) => return Err(e),
                }
            }
        }
    }
}

impl Drop for UdpSocket {
    fn drop(&mut self) {
        self.shutdown().ok();
        SOCKET_SET.remove(self.handle);
        if let Some(local) = self.local_addr.write().take() {
            UDP_PORTS.lock().remove(&local.port);
        }
    }
}

fn get_ephemeral_port(ports: &BTreeSet<u16>) -> AxResult<u16> {
    const PORT_START: u16 = 0xc000;
    const PORT_END: u16 = 0xffff;
    static CURR: Mutex<u16> = Mutex::new(PORT_START);
    let mut curr = CURR.lock();

    for _ in PORT_START..=PORT_END {
        let port = *curr;
        *curr = if port == PORT_END { PORT_START } else { port + 1 };
        if !ports.contains(&port) {
            return Ok(port);
        }
    }
    Err(AxError::AddrInUse)
}
