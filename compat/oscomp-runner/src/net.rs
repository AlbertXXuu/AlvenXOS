
//! Network syscall implementations.
//!
//! This module provides socket syscalls by wrapping axstd's networking API
//! (which is built on top of axnet/smoltcp) and managing socket file descriptors
//! in the process's fd table.

extern crate alloc;

use alloc::sync::Arc;
use axerrno::{AxError, AxResult, LinuxError};
use axhal::paging::MappingFlags;
use axstd::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use axstd::os::arceos::api::net::{self as api, AxTcpSocketHandle, AxUdpSocketHandle};
use memory_addr::VirtAddr;

use crate::process::{FdKind, MemPipe, O_RDWR};

/// Create a connected AF_UNIX stream socket pair backed by two in-kernel
/// byte queues.  Each endpoint can both read and write.
pub fn sys_socketpair(
    domain: usize,
    socktype: usize,
    _protocol: usize,
    sv_ptr: usize,
) -> AxResult<isize> {
    if domain != AF_UNIX || (socktype & 0xf) != SOCK_STREAM {
        return Err(AxError::Unsupported);
    }
    let a_to_b = Arc::new(MemPipe::new());
    let b_to_a = Arc::new(MemPipe::new());

    // 阶段 7：honour `SOCK_CLOEXEC` / `SOCK_NONBLOCK` on both ends, like
    // `socketpair(2)`. Both descriptors are ordinary fd-table entries here, so
    // the bits simply join the access mode.
    let fd_flags = O_RDWR | (socktype & (SOCK_CLOEXEC | SOCK_NONBLOCK)) as u32;

    let pcb = crate::task::current_pcb();
    let guard = pcb.lock();
    let mut table = guard.fd_table.lock();
    let a = table
        .alloc_entry(
            fd_flags,
            alloc::string::String::from("socketpair:[a]"),
            FdKind::SocketPair {
                rx: b_to_a.clone(),
                tx: a_to_b.clone(),
            },
        )
        .ok_or(AxError::NoMemory)?;
    let b = table
        .alloc_entry(
            fd_flags,
            alloc::string::String::from("socketpair:[b]"),
            FdKind::SocketPair {
                rx: a_to_b,
                tx: b_to_a,
            },
        )
        .ok_or(AxError::NoMemory)?;

    let mut bytes = [0u8; 8];
    bytes[0..4].copy_from_slice(&(a as u32).to_le_bytes());
    bytes[4..8].copy_from_slice(&(b as u32).to_le_bytes());
    guard
        .aspace
        .lock()
        .write(VirtAddr::from_usize(sv_ptr), &bytes)?;
    Ok(0)
}

// ============================================================
// Socket types
// ============================================================

/// AF_UNIX constant
const AF_UNIX: usize = 1;

/// AF_INET constant
const AF_INET: usize = 2;

/// SOCK_STREAM constant
const SOCK_STREAM: usize = 1;

/// SOCK_DGRAM constant
const SOCK_DGRAM: usize = 2;

/// SOCK_NONBLOCK (== O_NONBLOCK)
const SOCK_NONBLOCK: usize = 0o4000;

/// SOCK_CLOEXEC (== O_CLOEXEC)
///
/// 阶段 7：without this bit `socket()` could not create a close-on-exec socket,
/// which is how `posix_spawn()`-style code avoids leaking listening sockets into
/// the next image.
const SOCK_CLOEXEC: usize = 0o2000000;

/// IPPROTO_TCP constant
const IPPROTO_TCP: usize = 6;

/// IPPROTO_UDP constant
const IPPROTO_UDP: usize = 17;

/// SHUT_RDWR constant
const SHUT_RDWR: usize = 2;

// IPv4 sockets keep the same handle across bind, listen and connect. A
// duplicated or inherited file descriptor therefore observes the same state.
pub enum Socket {
    Tcp(AxTcpSocketHandle),
    Udp(AxUdpSocketHandle),
}

pub(crate) struct SocketPoll {
    readable: bool,
    writable: bool,
    error: bool,
    hung_up: bool,
}

impl SocketPoll {
    pub(crate) const READ: u32 = 0x0001 | 0x0040; // POLLIN | POLLRDNORM
    pub(crate) const WRITE: u32 = 0x0004 | 0x0100; // POLLOUT | POLLWRNORM
    pub(crate) const ERROR: u32 = 0x0008;
    pub(crate) const HANG_UP: u32 = 0x0010;

    /// ppoll and epoll use the same requestable bits and unconditional errors.
    pub(crate) fn events(&self, requested: u32) -> u32 {
        let mut events = 0;
        if self.readable {
            events |= requested & Self::READ;
        }
        if self.writable {
            events |= requested & Self::WRITE;
        }
        if self.error {
            events |= Self::ERROR;
        }
        if self.hung_up {
            events |= Self::HANG_UP;
        }
        events
    }
}

pub(crate) fn poll_interfaces() -> AxResult<()> {
    api::ax_poll_interfaces().map_err(AxError::from)
}

impl Socket {
    fn add_to_fd_table(self, flags: u32) -> AxResult<usize> {
        let pcb = crate::task::current_pcb();
        let guard = pcb.lock();
        let mut table = guard.fd_table.lock();
        let fd = table.alloc_net_fd().ok_or(AxError::from(LinuxError::EMFILE))?;
        table.set_socket(fd, Arc::new(self), O_RDWR | flags);
        Ok(fd)
    }

    pub(crate) fn from_fd(fd: usize) -> AxResult<Arc<Self>> {
        let pcb = crate::task::current_pcb();
        let guard = pcb.lock();
        let table = guard.fd_table.lock();
        table.fd_flags(fd)?;
        table.get_socket(fd).cloned().ok_or(AxError::from(LinuxError::ENOTSOCK))
    }

    pub(crate) fn set_nonblocking(&self, nonblocking: bool) -> AxResult {
        match self {
            Self::Tcp(socket) => api::ax_tcp_set_nonblocking(socket, nonblocking),
            Self::Udp(socket) => api::ax_udp_set_nonblocking(socket, nonblocking),
        }.map_err(AxError::from)
    }

    pub(crate) fn is_nonblocking(&self) -> bool {
        match self {
            Self::Tcp(socket) => api::ax_tcp_is_nonblocking(socket),
            Self::Udp(socket) => api::ax_udp_is_nonblocking(socket),
        }
    }

    pub(crate) fn poll(&self) -> AxResult<SocketPoll> {
        let (state, error, hung_up) = match self {
            Self::Tcp(socket) => api::ax_tcp_poll_with_connect_status(socket)?,
            Self::Udp(socket) => (api::ax_udp_poll(socket)?, false, false),
        };
        Ok(SocketPoll {
            readable: state.readable,
            writable: state.writable,
            error,
            hung_up,
        })
    }

    /// Pair readiness with the epochs that were current during the sample.
    /// `None` leaves the caller's edge history intact when the sample is unstable.
    pub(crate) fn epoll_sample(&self, requested: u32) -> AxResult<Option<(u32, [u64; 3])>> {
        for _ in 0..3 {
            let before = self.readiness_epochs();
            let readiness = self.poll();
            let after = self.readiness_epochs();
            if before == after {
                return Ok(Some((readiness?.events(requested), after)));
            }
        }
        Ok(None)
    }

    fn readiness_epochs(&self) -> [u64; 3] {
        match self {
            Self::Tcp(socket) => api::ax_tcp_readiness_epochs(socket),
            Self::Udp(socket) => api::ax_udp_readiness_epochs(socket),
        }
    }

    fn local_addr(&self) -> AxResult<SocketAddr> {
        let result = match self {
            Self::Tcp(socket) => api::ax_tcp_socket_addr(socket),
            Self::Udp(socket) => api::ax_udp_socket_addr(socket),
        };
        match result.map_err(AxError::from) {
            Err(AxError::NotConnected) => Ok(ANY_IPV4),
            other => other,
        }
    }

    fn peer_addr(&self) -> AxResult<SocketAddr> {
        match self {
            Self::Tcp(socket) => api::ax_tcp_peer_addr(socket),
            Self::Udp(socket) => api::ax_udp_peer_addr(socket),
        }.map_err(AxError::from)
    }
}

const ANY_IPV4: SocketAddr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0));
const SOCKADDR_IN_LEN: usize = 16;

fn read_sockaddr(addr: usize, len: usize) -> AxResult<SocketAddr> {
    if len < SOCKADDR_IN_LEN {
        return Err(AxError::InvalidInput);
    }
    if addr == 0 {
        return Err(AxError::BadAddress);
    }

    let pcb = crate::task::current_pcb();
    let guard = pcb.lock();
    let aspace = guard.aspace.lock();
    let mut buf = [0u8; SOCKADDR_IN_LEN];
    aspace.read(VirtAddr::from_usize(addr), &mut buf)
        .map_err(|_| AxError::BadAddress)?;

    if u16::from_ne_bytes([buf[0], buf[1]]) != AF_INET as u16 {
        return Err(AxError::from(LinuxError::EAFNOSUPPORT));
    }
    let port = u16::from_be_bytes([buf[2], buf[3]]);
    let ip = Ipv4Addr::new(buf[4], buf[5], buf[6], buf[7]);
    Ok(SocketAddr::V4(SocketAddrV4::new(ip, port)))
}

fn sockaddr_capacity(addr: usize, len_ptr: usize) -> AxResult<Option<usize>> {
    if addr == 0 {
        return Ok(None);
    }
    if len_ptr == 0 {
        return Err(AxError::BadAddress);
    }
    let pcb = crate::task::current_pcb();
    let guard = pcb.lock();
    let aspace = guard.aspace.lock();
    let mut len = [0; 4];
    aspace.read(VirtAddr::from_usize(len_ptr), &mut len)
        .map_err(|_| AxError::BadAddress)?;
    Ok(Some((u32::from_ne_bytes(len) as usize).min(SOCKADDR_IN_LEN)))
}

fn write_sockaddr(addr: usize, len_ptr: usize, capacity: usize, address: SocketAddr) -> AxResult {
    let SocketAddr::V4(address) = address else {
        return Err(AxError::from(LinuxError::EAFNOSUPPORT));
    };
    let mut buf = [0u8; SOCKADDR_IN_LEN];
    buf[0..2].copy_from_slice(&(AF_INET as u16).to_ne_bytes());
    buf[2..4].copy_from_slice(&address.port().to_be_bytes());
    buf[4..8].copy_from_slice(&address.ip().octets());

    let pcb = crate::task::current_pcb();
    let guard = pcb.lock();
    let mut aspace = guard.aspace.lock();
    if capacity != 0 {
        aspace.write(VirtAddr::from_usize(addr), &buf[..capacity])
            .map_err(|_| AxError::BadAddress)?;
    }
    aspace.write(VirtAddr::from_usize(len_ptr), &(SOCKADDR_IN_LEN as u32).to_ne_bytes())
        .map_err(|_| AxError::BadAddress)
}

pub fn sys_socket(domain: usize, socktype: usize, protocol: usize) -> AxResult<isize> {
    if domain != AF_INET {
        return Err(AxError::from(LinuxError::EAFNOSUPPORT));
    }
    let flags = socktype & (SOCK_CLOEXEC | SOCK_NONBLOCK);
    let socket = match (socktype & !flags, protocol) {
        (SOCK_STREAM, IPPROTO_TCP | 0) => Socket::Tcp(api::ax_tcp_socket()),
        (SOCK_DGRAM, IPPROTO_UDP | 0) => Socket::Udp(api::ax_udp_socket()),
        _ => return Err(AxError::InvalidInput),
    };
    socket.set_nonblocking(flags & SOCK_NONBLOCK != 0)?;
    socket.add_to_fd_table(flags as u32).map(|fd| fd as isize)
}

pub fn sys_bind(fd: usize, addr_ptr: usize, addrlen: usize) -> AxResult<isize> {
    let socket = Socket::from_fd(fd)?;
    let addr = read_sockaddr(addr_ptr, addrlen)?;
    let result = match &*socket {
        Socket::Tcp(socket) => api::ax_tcp_bind(socket, addr),
        Socket::Udp(socket) => api::ax_udp_bind(socket, addr),
    };
    result.map_err(AxError::from).map_err(|error| {
        if error == AxError::NoSuchDevice {
            AxError::from(LinuxError::EADDRNOTAVAIL)
        } else {
            error
        }
    })?;
    Ok(0)
}

pub fn sys_listen(fd: usize, backlog: usize) -> AxResult<isize> {
    let socket = Socket::from_fd(fd)?;
    match &*socket {
        Socket::Tcp(socket) => api::ax_tcp_listen(socket, backlog)?,
        Socket::Udp(_) => return Err(AxError::from(LinuxError::EOPNOTSUPP)),
    }
    Ok(0)
}

pub fn sys_accept(fd: usize, addr_ptr: usize, addrlen_ptr: usize) -> AxResult<isize> {
    sys_accept4(fd, addr_ptr, addrlen_ptr, 0)
}

pub fn sys_accept4(
    fd: usize,
    addr_ptr: usize,
    addrlen_ptr: usize,
    flags: usize,
) -> AxResult<isize> {
    if flags & !(SOCK_CLOEXEC | SOCK_NONBLOCK) != 0 {
        return Err(AxError::InvalidInput);
    }
    let socket = Socket::from_fd(fd)?;
    let Socket::Tcp(listener) = &*socket else {
        return Err(AxError::from(LinuxError::EOPNOTSUPP));
    };
    let capacity = sockaddr_capacity(addr_ptr, addrlen_ptr)?;
    let (stream, address) = api::ax_tcp_accept(listener)?;
    if let Some(capacity) = capacity {
        write_sockaddr(addr_ptr, addrlen_ptr, capacity, address)?;
    }
    let accepted = Socket::Tcp(stream);
    accepted.set_nonblocking(flags & SOCK_NONBLOCK != 0)?;
    accepted.add_to_fd_table(flags as u32).map(|fd| fd as isize)
}

pub fn sys_connect(fd: usize, addr_ptr: usize, addrlen: usize) -> AxResult<isize> {
    let socket = Socket::from_fd(fd)?;
    let addr = read_sockaddr(addr_ptr, addrlen)?;
    let result = match &*socket {
        Socket::Tcp(socket) => api::ax_tcp_connect(socket, addr),
        Socket::Udp(socket) => api::ax_udp_connect(socket, addr),
    };
    result.map_err(AxError::from).map_err(|error| {
        if error == AxError::ResourceBusy {
            AxError::from(LinuxError::EALREADY)
        } else {
            error
        }
    })?;
    Ok(0)
}

fn autobind_udp(socket: &AxUdpSocketHandle) -> AxResult {
    if api::ax_udp_socket_addr(socket).is_err() {
        if let Err(error) = api::ax_udp_bind(socket, ANY_IPV4) {
            // A shared descriptor may have become bound between the two calls.
            if api::ax_udp_socket_addr(socket).is_err() {
                return Err(error.into());
            }
        }
    }
    Ok(())
}

pub(crate) fn send_udp(socket: &AxUdpSocketHandle, buf: &[u8]) -> AxResult<usize> {
    api::ax_udp_send(socket, buf).map_err(AxError::from)
}

pub(crate) fn recv_udp(
    socket: &AxUdpSocketHandle,
    buf: &mut [u8],
) -> AxResult<(usize, SocketAddr)> {
    autobind_udp(socket)?;
    api::ax_udp_recv_from(socket, buf).map_err(AxError::from)
}

pub fn sys_sendto(
    fd: usize,
    buf_ptr: usize,
    len: usize,
    _flags: usize,
    addr_ptr: usize,
    addrlen: usize,
) -> AxResult<isize> {
    let socket = Socket::from_fd(fd)?;
    let mut buf = alloc::vec![0u8; len];
    if len != 0 {
        if buf_ptr == 0 {
            return Err(AxError::BadAddress);
        }
        let pcb = crate::task::current_pcb();
        let guard = pcb.lock();
        guard.aspace.lock().read(VirtAddr::from_usize(buf_ptr), &mut buf)
            .map_err(|_| AxError::BadAddress)?;
    }

    let n = match &*socket {
        Socket::Tcp(socket) => api::ax_tcp_send(socket, &buf)?,
        Socket::Udp(socket) if addr_ptr != 0 => {
            let addr = read_sockaddr(addr_ptr, addrlen)?;
            autobind_udp(socket)?;
            api::ax_udp_send_to(socket, &buf, addr)?
        }
        Socket::Udp(socket) => send_udp(socket, &buf)?,
    };
    Ok(n as isize)
}

pub fn sys_recvfrom(
    fd: usize,
    buf_ptr: usize,
    len: usize,
    _flags: usize,
    addr_ptr: usize,
    addrlen_ptr: usize,
) -> AxResult<isize> {
    let socket = Socket::from_fd(fd)?;
    if len != 0 && buf_ptr == 0 {
        return Err(AxError::BadAddress);
    }
    let capacity = sockaddr_capacity(addr_ptr, addrlen_ptr)?;
    let mut buf = alloc::vec![0u8; len];
    let (n, address) = match &*socket {
        Socket::Tcp(socket) => {
            if len == 0 {
                return Ok(0);
            }
            let n = api::ax_tcp_recv(socket, &mut buf)?;
            (n, api::ax_tcp_peer_addr(socket).ok())
        }
        Socket::Udp(socket) => {
            let (n, addr) = recv_udp(socket, &mut buf)?;
            (n, Some(addr))
        }
    };
    if n != 0 {
        let pcb = crate::task::current_pcb();
        let guard = pcb.lock();
        guard.aspace.lock().write(VirtAddr::from_usize(buf_ptr), &buf[..n])
            .map_err(|_| AxError::BadAddress)?;
    }
    if let (Some(capacity), Some(address)) = (capacity, address) {
        write_sockaddr(addr_ptr, addrlen_ptr, capacity, address)?;
    }
    Ok(n as isize)
}

pub fn sys_send(fd: usize, buf_ptr: usize, len: usize, flags: usize) -> AxResult<isize> {
    sys_sendto(fd, buf_ptr, len, flags, 0, 0)
}

pub fn sys_recv(fd: usize, buf_ptr: usize, len: usize, flags: usize) -> AxResult<isize> {
    sys_recvfrom(fd, buf_ptr, len, flags, 0, 0)
}

/// Full-duplex shutdown is supported by the TCP backend.
pub fn sys_shutdown(fd: usize, how: usize) -> AxResult<isize> {
    let socket = Socket::from_fd(fd)?;
    if how > SHUT_RDWR {
        return Err(AxError::InvalidInput);
    }
    socket.peer_addr()?;
    match &*socket {
        Socket::Tcp(socket) if how == SHUT_RDWR => api::ax_tcp_shutdown(socket)?,
        _ => return Err(AxError::from(LinuxError::EOPNOTSUPP)),
    }
    Ok(0)
}

pub fn sys_getsockname(fd: usize, addr_ptr: usize, addrlen_ptr: usize) -> AxResult<isize> {
    let socket = Socket::from_fd(fd)?;
    let capacity = sockaddr_capacity(addr_ptr, addrlen_ptr)?.ok_or(AxError::BadAddress)?;
    write_sockaddr(addr_ptr, addrlen_ptr, capacity, socket.local_addr()?)?;
    Ok(0)
}

pub fn sys_getpeername(fd: usize, addr_ptr: usize, addrlen_ptr: usize) -> AxResult<isize> {
    let socket = Socket::from_fd(fd)?;
    let capacity = sockaddr_capacity(addr_ptr, addrlen_ptr)?.ok_or(AxError::BadAddress)?;
    write_sockaddr(addr_ptr, addrlen_ptr, capacity, socket.peer_addr()?)?;
    Ok(0)
}

pub fn sys_setsockopt(fd: usize, level: usize, optname: usize, optval_ptr: usize, optlen: usize) -> AxResult<isize> {
    axlog::debug!("sys_setsockopt <= fd={}, level={}, optname={}, optval_ptr={:#x}, optlen={}",
        fd, level, optname, optval_ptr, optlen);
    Socket::from_fd(fd)?;
    Ok(0)
}

// SOCKOPT fields here are at most four bytes, so validating both endpoints
// checks every PTE they can touch. Use the logical area to allow writable COW.
fn check_sockopt_span(
    aspace: &axmm::AddrSpace,
    ptr: usize,
    len: usize,
    access: MappingFlags,
) -> AxResult<()> {
    if len == 0 {
        return Ok(());
    }
    let end = ptr.checked_add(len).ok_or(AxError::BadAddress)?;
    let start = VirtAddr::from_usize(ptr);
    if ptr == 0 || start < aspace.base() || VirtAddr::from_usize(end) > aspace.end()
        || !aspace.can_access_range(start, len, MappingFlags::USER | access)
    {
        return Err(AxError::BadAddress);
    }
    let pte_access = MappingFlags::USER | (access & MappingFlags::READ);
    for addr in [start, VirtAddr::from_usize(end - 1)] {
        let (_, flags, _) = aspace.query(addr).map_err(|_| AxError::BadAddress)?;
        if !flags.contains(pte_access) {
            return Err(AxError::BadAddress);
        }
    }
    Ok(())
}

pub fn sys_getsockopt(
    fd: usize,
    level: usize,
    optname: usize,
    optval_ptr: usize,
    optlen_ptr: usize,
) -> AxResult<isize> {
    const SOL_SOCKET: usize = 1;
    const SO_ERROR: usize = 4;
    let socket = Socket::from_fd(fd)?;
    if (level, optname) != (SOL_SOCKET, SO_ERROR) {
        axlog::debug!("sys_getsockopt <= fd={}, level={}, optname={}", fd, level, optname);
        return Ok(0);
    }

    let pcb = crate::task::current_pcb();
    let mut raw_len = [0u8; core::mem::size_of::<i32>()];
    {
        let guard = pcb.lock();
        let aspace = guard.aspace.lock();
        check_sockopt_span(&aspace, optlen_ptr, raw_len.len(), MappingFlags::READ)?;
        aspace.read(VirtAddr::from_usize(optlen_ptr), &mut raw_len)
            .map_err(|_| AxError::BadAddress)?;
    }
    let len = i32::from_ne_bytes(raw_len);
    if len < 0 {
        return Err(AxError::InvalidInput);
    }
    let copied_len = (len as usize).min(raw_len.len());

    // Advance the connection before taking the address-space lock. The
    // copy-out transaction below holds no interface or socket-set lock.
    if let Socket::Tcp(tcp) = socket.as_ref() {
        poll_interfaces()?;
        api::ax_tcp_poll(tcp)?;
    }

    let guard = pcb.lock();
    let mut aspace = guard.aspace.lock();
    check_sockopt_span(&aspace, optval_ptr, copied_len, MappingFlags::WRITE)?;
    check_sockopt_span(&aspace, optlen_ptr, raw_len.len(), MappingFlags::WRITE)?;
    let mut copyout = |errno: i32| {
        if copied_len != 0
            && aspace.write(VirtAddr::from_usize(optval_ptr), &errno.to_ne_bytes()[..copied_len]).is_err()
        {
            return false;
        }
        aspace.write(VirtAddr::from_usize(optlen_ptr), &(copied_len as i32).to_ne_bytes()).is_ok()
    };

    let copied = match socket.as_ref() {
        Socket::Tcp(tcp) => api::ax_tcp_copy_connect_error(tcp, &mut |error| {
            copyout(error.map_or(0, |error| LinuxError::from(AxError::from(error)).code() as i32))
        }),
        Socket::Udp(_) => copyout(0),
    };
    if !copied {
        return Err(AxError::BadAddress);
    }
    Ok(0)
}
