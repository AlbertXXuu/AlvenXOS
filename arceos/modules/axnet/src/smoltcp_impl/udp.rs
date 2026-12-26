use alloc::collections::{BTreeMap, VecDeque};
use alloc::vec::Vec;
use core::net::SocketAddr;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use axerrno::{AxError, AxResult, ax_err};
use axio::PollState;
use axsync::Mutex;
use spin::RwLock;

use smoltcp::iface::{SocketHandle, SocketSet};
use smoltcp::socket::udp::{self, BindError, SendError, UdpMetadata};
use smoltcp::wire::{IpAddress, IpCidr, IpEndpoint, IpListenEndpoint};

use super::addr::{IPV4_LOOPBACK, endpoint_to_sockaddr, loopback_source, sockaddr_to_endpoint};
use super::{ETH0, SOCKET_SET, SocketSetWrapper, UDP_RX_BUF_LEN};

const UDP_RX_PACKETS: usize = 8;
pub(super) static UDP_PORTS: Mutex<BTreeMap<u16, UdpPort>> = Mutex::new(BTreeMap::new());
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

struct Datagram {
    data: Vec<u8>,
    source: IpEndpoint,
}

struct Binding {
    id: u64,
    local: IpAddress,
    peer: Option<IpEndpoint>,
    reuse_addr: bool,
    received: VecDeque<Datagram>,
    received_bytes: usize,
    read_epoch: u64,
}

impl Binding {
    fn new(id: u64, local: IpAddress, reuse_addr: bool) -> Self {
        Self {
            id,
            local,
            peer: None,
            reuse_addr,
            received: VecDeque::new(),
            received_bytes: 0,
            read_epoch: 0,
        }
    }

    fn enqueue(&mut self, data: &[u8], source: IpEndpoint) {
        if self.received.len() == UDP_RX_PACKETS
            || data.len() > UDP_RX_BUF_LEN - self.received_bytes
            || self.received.try_reserve(1).is_err()
        {
            return;
        }
        let mut packet = Vec::new();
        if packet.try_reserve_exact(data.len()).is_err() {
            return;
        }
        packet.extend_from_slice(data);
        self.received_bytes += data.len();
        self.received.push_back(Datagram {
            data: packet,
            source,
        });
    }

    fn set_peer(&mut self, peer: IpEndpoint) {
        if self.peer == Some(peer) {
            return;
        }
        let was_readable = !self.received.is_empty();
        self.received.retain(|packet| packet.source == peer);
        self.received_bytes = self.received.iter().map(|packet| packet.data.len()).sum();
        if self.peer.is_some() || (was_readable && self.received.is_empty()) {
            self.read_epoch = self.read_epoch.wrapping_add(1);
        }
        self.peer = Some(peer);
    }

    fn receive(&mut self, buf: &mut [u8], peek: bool) -> AxResult<(usize, SocketAddr)> {
        let packet = self.received.front().ok_or(AxError::WouldBlock)?;
        let len = packet.data.len().min(buf.len());
        buf[..len].copy_from_slice(&packet.data[..len]);
        let source = endpoint_to_sockaddr(packet.source);
        if !peek {
            let consumed = packet.data.len();
            self.received.pop_front();
            self.received_bytes -= consumed;
            if self.received.is_empty() {
                self.read_epoch = self.read_epoch.wrapping_add(1);
            }
        }
        Ok((len, source))
    }
}

/// smoltcp delivers a datagram to the first matching native socket, before a
/// logical socket can check its peer. Use one native socket per port and choose
/// the binding before putting the datagram in a caller's receive queue.
pub(super) struct UdpPort {
    handle: SocketHandle,
    bindings: Vec<Binding>,
    write_epoch: u64,
}

impl UdpPort {
    fn new(port: u16) -> AxResult<Self> {
        let mut socket = SocketSetWrapper::new_udp_socket();
        socket
            .bind(IpListenEndpoint { addr: None, port })
            .map_err(|error| match error {
                BindError::InvalidState => AxError::AlreadyExists,
                BindError::Unaddressable => AxError::InvalidInput,
            })?;
        Ok(Self {
            handle: SOCKET_SET.add(socket),
            bindings: Vec::new(),
            write_epoch: 0,
        })
    }

    fn binding(&self, id: u64) -> AxResult<&Binding> {
        self.bindings
            .iter()
            .find(|entry| entry.id == id)
            .ok_or(AxError::NotConnected)
    }

    fn binding_mut(&mut self, id: u64) -> AxResult<&mut Binding> {
        self.bindings
            .iter_mut()
            .find(|entry| entry.id == id)
            .ok_or(AxError::NotConnected)
    }

    fn bind(&mut self, id: u64, address: IpAddress, reuse_addr: bool) -> AxResult {
        let ipv4 = matches!(address, IpAddress::Ipv4(_));
        for existing in &self.bindings {
            let overlap = same_family(address, existing.local)
                && (address == existing.local
                    || address.is_unspecified()
                    || existing.local.is_unspecified());
            if overlap && !(ipv4 && reuse_addr && existing.reuse_addr) {
                return Err(AxError::AddrInUse);
            }
        }
        self.bindings.push(Binding::new(id, address, reuse_addr));
        Ok(())
    }

    pub(super) fn receive_pending(&mut self, sockets: &mut SocketSet<'_>, local_ips: &[IpCidr]) {
        let socket = sockets.get_mut::<udp::Socket<'_>>(self.handle);
        while let Ok((data, meta)) = socket.recv() {
            let Some(local) = meta.local_address else {
                continue;
            };
            if let Some(binding) = self.recipient(local, meta.endpoint, local_ips) {
                binding.enqueue(data, meta.endpoint);
            }
        }
    }

    fn recipient(
        &mut self,
        local: IpAddress,
        source: IpEndpoint,
        local_ips: &[IpCidr],
    ) -> Option<&mut Binding> {
        // Keep the native UDP acceptance rules for broadcasts, including a
        // subnet-local IPv4 broadcast that would otherwise look unicast.
        let broadcast =
            match local {
                IpAddress::Ipv4(ip) => ip.is_broadcast()
                    || local_ips.iter().any(
                        |cidr| matches!(cidr, IpCidr::Ipv4(ipv4) if ipv4.broadcast() == Some(ip)),
                    ),
                IpAddress::Ipv6(_) => false,
            };
        let any_local = broadcast || local.is_multicast();
        self.bindings
            .iter_mut()
            .filter(|entry| {
                same_family(entry.local, local)
                    && (any_local || entry.local == local || entry.local.is_unspecified())
                    && entry.peer.is_none_or(|peer| peer == source)
            })
            // Connected sockets take precedence over wildcard peers. An exact
            // local address beats INADDR_ANY within either group.
            .max_by_key(|entry| (entry.peer.is_some(), entry.local == local))
    }

    fn send(&mut self, data: &[u8], local: Option<IpAddress>, peer: IpEndpoint) -> AxResult<usize> {
        SOCKET_SET.with_socket_mut::<udp::Socket, _, _>(self.handle, |socket| {
            if !socket.can_send() {
                self.write_epoch = self.write_epoch.wrapping_add(1);
                return Err(AxError::WouldBlock);
            }
            socket
                .send_slice(
                    data,
                    UdpMetadata {
                        endpoint: peer,
                        local_address: local,
                        meta: Default::default(),
                    },
                )
                .map_err(|error| match error {
                    SendError::BufferFull => AxError::WouldBlock,
                    SendError::Unaddressable => AxError::ConnectionRefused,
                })?;
            if !socket.can_send() {
                self.write_epoch = self.write_epoch.wrapping_add(1);
            }
            Ok(data.len())
        })
    }
}

fn same_family(lhs: IpAddress, rhs: IpAddress) -> bool {
    core::mem::discriminant(&lhs) == core::mem::discriminant(&rhs)
}

/// A UDP socket that provides POSIX-like APIs.
pub struct UdpSocket {
    id: u64,
    local_addr: RwLock<Option<IpEndpoint>>,
    nonblock: AtomicBool,
    reuse_addr: AtomicBool,
}

impl UdpSocket {
    /// Creates a new, initially unbound UDP socket.
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            local_addr: RwLock::new(None),
            nonblock: AtomicBool::new(false),
            reuse_addr: AtomicBool::new(false),
        }
    }

    /// Returns the local socket address.
    pub fn local_addr(&self) -> AxResult<SocketAddr> {
        let mut local = self.bound_address()?;
        if local.addr.is_unspecified()
            && self
                .remote_endpoint()
                .is_ok_and(|peer| peer.addr == IPV4_LOOPBACK)
        {
            local.addr = IPV4_LOOPBACK;
        }
        Ok(endpoint_to_sockaddr(local))
    }

    /// Returns the remote socket address after connect.
    pub fn peer_addr(&self) -> AxResult<SocketAddr> {
        self.remote_endpoint().map(endpoint_to_sockaddr)
    }

    /// Returns whether socket operations should avoid blocking.
    pub fn is_nonblocking(&self) -> bool {
        self.nonblock.load(Ordering::Acquire)
    }

    /// Changes the socket's blocking mode.
    pub fn set_nonblocking(&self, nonblocking: bool) {
        self.nonblock.store(nonblocking, Ordering::Release);
    }

    /// Returns the configured SO_REUSEADDR value.
    pub fn reuse_addr(&self) -> bool {
        self.reuse_addr.load(Ordering::Acquire)
    }

    /// Changes SO_REUSEADDR for subsequent overlapping IPv4 binds.
    pub fn set_reuse_addr(&self, enabled: bool) -> AxResult {
        let local = self.local_addr.write();
        if let Some(local) = *local {
            let mut ports = UDP_PORTS.lock();
            let port = ports.get_mut(&local.port).ok_or(AxError::NotConnected)?;
            port.binding_mut(self.id)?.reuse_addr = enabled;
        }
        self.reuse_addr.store(enabled, Ordering::Release);
        Ok(())
    }

    /// Binds the local socket address.
    pub fn bind(&self, local_addr: SocketAddr) -> AxResult {
        let mut bound = self.local_addr.write();
        if bound.is_some() {
            return ax_err!(InvalidInput, "socket bind() failed: already bound");
        }
        let mut local = sockaddr_to_endpoint(local_addr);
        if !local.addr.is_unspecified() && !ETH0.iface.lock().has_ip_addr(local.addr) {
            return Err(AxError::NoSuchDevice);
        }
        let mut ports = UDP_PORTS.lock();
        if local.port == 0 {
            local.port = get_ephemeral_port(&ports)?;
        }
        let reuse_addr = self.reuse_addr();
        if let Some(port) = ports.get_mut(&local.port) {
            port.bind(self.id, local.addr, reuse_addr)?;
        } else {
            let mut port = UdpPort::new(local.port)?;
            port.bindings
                .push(Binding::new(self.id, local.addr, reuse_addr));
            ports.insert(local.port, port);
        }
        *bound = Some(local);
        Ok(())
    }

    /// Sends a datagram to a specified peer.
    pub fn send_to(&self, buf: &[u8], remote_addr: SocketAddr) -> AxResult<usize> {
        self.send_to_impl(buf, remote_addr, false)
    }

    /// Attempts one addressed datagram send without changing blocking mode.
    pub fn try_send_to(&self, buf: &[u8], remote_addr: SocketAddr) -> AxResult<usize> {
        self.send_to_impl(buf, remote_addr, true)
    }

    fn send_to_impl(&self, buf: &[u8], remote_addr: SocketAddr, try_once: bool) -> AxResult<usize> {
        if remote_addr.port() == 0 || remote_addr.ip().is_unspecified() {
            return ax_err!(InvalidInput, "socket send_to() failed: invalid address");
        }
        self.send_impl(buf, sockaddr_to_endpoint(remote_addr), try_once)
    }

    /// Receives one datagram and its source address.
    pub fn recv_from(&self, buf: &mut [u8]) -> AxResult<(usize, SocketAddr)> {
        self.recv_impl(buf, false, false)
    }

    /// Inspects the next datagram without removing it.
    pub fn peek_from(&self, buf: &mut [u8]) -> AxResult<(usize, SocketAddr)> {
        self.recv_impl(buf, true, false)
    }

    /// Attempts one datagram receive or peek without changing blocking mode.
    pub fn try_recv_from(&self, buf: &mut [u8], peek: bool) -> AxResult<(usize, SocketAddr)> {
        self.recv_impl(buf, peek, true)
    }

    /// Selects the connected peer and binds an ephemeral port if needed.
    pub fn connect(&self, addr: SocketAddr) -> AxResult {
        if addr.port() == 0 || addr.ip().is_unspecified() {
            return Err(AxError::InvalidInput);
        }
        if self.local_addr.read().is_none() {
            let any = match addr {
                SocketAddr::V4(_) => core::net::Ipv4Addr::UNSPECIFIED.into(),
                SocketAddr::V6(_) => core::net::Ipv6Addr::UNSPECIFIED.into(),
            };
            if let Err(error) = self.bind(SocketAddr::new(any, 0)) {
                if self.local_addr.read().is_none() {
                    return Err(error);
                }
            }
        }
        let local = self.bound_address()?;
        let peer = sockaddr_to_endpoint(addr);
        if !same_family(local.addr, peer.addr) {
            return Err(AxError::InvalidInput);
        }
        loopback_source(
            (!local.addr.is_unspecified()).then_some(local.addr),
            peer.addr,
        )?;
        let mut ports = UDP_PORTS.lock();
        let port = ports.get_mut(&local.port).ok_or(AxError::NotConnected)?;
        port.binding_mut(self.id)?.set_peer(peer);
        Ok(())
    }

    /// Sends a datagram to the connected peer.
    pub fn send(&self, buf: &[u8]) -> AxResult<usize> {
        self.send_impl(buf, self.remote_endpoint()?, false)
    }

    /// Attempts one connected datagram send without changing blocking mode.
    pub fn try_send(&self, buf: &[u8]) -> AxResult<usize> {
        self.send_impl(buf, self.remote_endpoint()?, true)
    }

    /// Receives a datagram from the connected peer.
    pub fn recv(&self, buf: &mut [u8]) -> AxResult<usize> {
        self.remote_endpoint()?;
        self.recv_impl(buf, false, false).map(|(len, _)| len)
    }

    /// Releases the binding and closes the native socket when the port is idle.
    pub fn shutdown(&self) -> AxResult {
        let mut bound = self.local_addr.write();
        if let Some(local) = bound.take() {
            let mut ports = UDP_PORTS.lock();
            if let Some(port) = ports.get_mut(&local.port) {
                port.bindings.retain(|existing| existing.id != self.id);
                if port.bindings.is_empty() {
                    SOCKET_SET.remove(port.handle);
                    ports.remove(&local.port);
                }
            }
        }
        Ok(())
    }

    /// Versions of read drain and write backpressure. UDP has no handshake epoch.
    pub fn readiness_epochs(&self) -> [u64; 3] {
        let Ok(local) = self.bound_address() else {
            return [0; 3];
        };
        let ports = UDP_PORTS.lock();
        let Some(port) = ports.get(&local.port) else {
            return [0; 3];
        };
        let read_epoch = port
            .binding(self.id)
            .map_or(0, |binding| binding.read_epoch);
        [read_epoch, port.write_epoch, 0]
    }

    /// Returns whether one receive or send would make progress.
    pub fn poll(&self) -> AxResult<PollState> {
        let Ok(local) = self.bound_address() else {
            return Ok(PollState {
                readable: false,
                writable: false,
            });
        };
        let mut ports = UDP_PORTS.lock();
        let port = ports.get_mut(&local.port).ok_or(AxError::NotConnected)?;
        let readable = !port.binding(self.id)?.received.is_empty();
        let writable =
            SOCKET_SET.with_socket::<udp::Socket, _, _>(port.handle, |socket| socket.can_send());
        Ok(PollState { readable, writable })
    }

    fn bound_address(&self) -> AxResult<IpEndpoint> {
        self.local_addr.read().ok_or(AxError::NotConnected)
    }

    fn remote_endpoint(&self) -> AxResult<IpEndpoint> {
        let local = self.bound_address()?;
        let ports = UDP_PORTS.lock();
        let port = ports.get(&local.port).ok_or(AxError::NotConnected)?;
        port.binding(self.id)?.peer.ok_or(AxError::NotConnected)
    }

    fn send_impl(&self, buf: &[u8], peer: IpEndpoint, try_once: bool) -> AxResult<usize> {
        let local = self.bound_address()?;
        if !same_family(local.addr, peer.addr) {
            return Err(AxError::InvalidInput);
        }
        let source = loopback_source(
            (!local.addr.is_unspecified()).then_some(local.addr),
            peer.addr,
        )?;
        self.block_on(try_once, || {
            let mut ports = UDP_PORTS.lock();
            let port = ports.get_mut(&local.port).ok_or(AxError::NotConnected)?;
            port.binding(self.id)?;
            port.send(buf, source, peer)
        })
    }

    fn recv_impl(
        &self,
        buf: &mut [u8],
        peek: bool,
        try_once: bool,
    ) -> AxResult<(usize, SocketAddr)> {
        let local = self.bound_address()?;
        self.block_on(try_once, || {
            let mut ports = UDP_PORTS.lock();
            let port = ports.get_mut(&local.port).ok_or(AxError::NotConnected)?;
            port.binding_mut(self.id)?.receive(buf, peek)
        })
    }

    fn block_on<F, T>(&self, try_once: bool, mut operation: F) -> AxResult<T>
    where
        F: FnMut() -> AxResult<T>,
    {
        loop {
            SOCKET_SET.poll_interfaces();
            match operation() {
                Err(AxError::WouldBlock) if !try_once && !self.is_nonblocking() => {
                    axtask::yield_now()
                }
                result => return result,
            }
        }
    }
}

impl Drop for UdpSocket {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

fn get_ephemeral_port(ports: &BTreeMap<u16, UdpPort>) -> AxResult<u16> {
    const PORT_START: u16 = 0xc000;
    const PORT_END: u16 = 0xffff;
    static CURR: Mutex<u16> = Mutex::new(PORT_START);
    let mut curr = CURR.lock();

    for _ in PORT_START..=PORT_END {
        let port = *curr;
        *curr = if port == PORT_END {
            PORT_START
        } else {
            port + 1
        };
        if !ports.contains_key(&port) {
            return Ok(port);
        }
    }
    Err(AxError::AddrInUse)
}
