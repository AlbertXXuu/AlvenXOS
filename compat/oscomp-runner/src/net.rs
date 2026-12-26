//! Runner socket syscalls and the shared IPv4 readiness path.
//!
//! The descriptor APIs use a stable axnet handle. Sockaddr, message and option
//! marshalling uses runner user-memory helpers before calling the network stack.

extern crate alloc;

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;

use axerrno::{AxError, AxResult, LinuxError};
use axhal::paging::MappingFlags;
use axstd::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use axstd::os::arceos::api::AxError as ArceosError;
use axstd::os::arceos::api::net::{self as api, AxTcpSocketHandle, AxUdpSocketHandle};
use axsync::spin::SpinNoIrq;
use memory_addr::VirtAddr;

use crate::process::{FdKind, MemPipe, O_RDWR};

// ============================================================
// Constants
// ============================================================

/// `AF_UNIX`: only connected pairs are supported (see [`sys_socketpair`]).
const AF_UNIX: usize = 1;
/// `AF_INET`: the only address family this stack serves.
const AF_INET: usize = 2;

/// `SOCK_STREAM`
const SOCK_STREAM: usize = 1;
/// `SOCK_DGRAM`
const SOCK_DGRAM: usize = 2;

/// `SOCK_NONBLOCK` (numerically equal to `O_NONBLOCK`)
const SOCK_NONBLOCK: usize = 0o4000;
/// `SOCK_CLOEXEC` (numerically equal to `O_CLOEXEC`)
const SOCK_CLOEXEC: usize = 0o2000000;

/// `IPPROTO_IP`
const IPPROTO_IP: usize = 0;
/// `IPPROTO_TCP`
const IPPROTO_TCP: usize = 6;
/// `IPPROTO_UDP`
const IPPROTO_UDP: usize = 17;

/// `SOL_SOCKET`
const SOL_SOCKET: usize = 1;

/// `SHUT_RD` / `SHUT_WR` / `SHUT_RDWR`
const SHUT_RD: usize = 0;
const SHUT_WR: usize = 1;
const SHUT_RDWR: usize = 2;

/// `SO_*` option numbers used by [`sys_setsockopt`] / [`sys_getsockopt`].
const SO_REUSEADDR: usize = 2;
const SO_TYPE: usize = 3;
const SO_ERROR: usize = 4;
const SO_SNDBUF: usize = 7;
const SO_RCVBUF: usize = 8;
const SO_KEEPALIVE: usize = 9;
const SO_LINGER: usize = 13;
const SO_REUSEPORT: usize = 15;
const SO_RCVTIMEO: usize = 20;
const SO_SNDTIMEO: usize = 21;
const SO_ACCEPTCONN: usize = 30;
const SO_PROTOCOL: usize = 38;
const SO_DOMAIN: usize = 39;
const SO_RCVTIMEO_NEW: usize = 66;
const SO_SNDTIMEO_NEW: usize = 67;

/// `TCP_NODELAY`
const TCP_NODELAY: usize = 1;

/// `MSG_*` flags. `MSG_NOSIGNAL`/`MSG_DONTROUTE` are accepted and ignored:
/// this kernel has no `SIGPIPE`-delivery to suppress and only one route.
const MSG_OOB: usize = 0x1;
const MSG_PEEK: usize = 0x2;
const MSG_TRUNC: usize = 0x20;
const MSG_DONTWAIT: usize = 0x40;

/// `sizeof(struct sockaddr_in)`
const SOCKADDR_IN_SIZE: usize = 16;
/// `sizeof(struct msghdr)` on a 64-bit target.
const MSGHDR_SIZE: usize = 56;
/// `sizeof(struct iovec)` on a 64-bit target.
const IOVEC_SIZE: usize = 16;
/// Both Linux timeval socket option layouts use two 64-bit values here.
const TIMEVAL_SIZE: usize = 16;

/// The socket both sides of an unbound descriptor report through
/// `getsockname()`: `0.0.0.0:0`, exactly like Linux.
const UNSPECIFIED_ADDR: SocketAddr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(0, 0, 0, 0), 0));


// ============================================================
// Socket objects
// ============================================================

/// A network socket, as stored in the descriptor table.
pub enum Socket {
    Tcp(TcpSocket),
    Udp(UdpSocket),
}

#[derive(Clone, Copy, Default)]
struct SocketTimeouts {
    receive: Option<Duration>,
    send: Option<Duration>,
}

pub(crate) struct SocketPoll {
    readable: bool,
    writable: bool,
    error: bool,
    hung_up: bool,
    read_closed: bool,
}

impl SocketPoll {
    pub(crate) const READ: u32 = 0x0001 | 0x0040; // POLLIN | POLLRDNORM
    pub(crate) const WRITE: u32 = 0x0004 | 0x0100; // POLLOUT | POLLWRNORM
    pub(crate) const ERROR: u32 = 0x0008;
    pub(crate) const READ_HANG_UP: u32 = 0x2000;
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
        if self.read_closed { events |= requested & Self::READ_HANG_UP; }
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
    /// Create an unbound TCP socket (`socket(AF_INET, SOCK_STREAM, ...)`).
    pub fn tcp(nonblock: bool) -> Self {
        Self::Tcp(TcpSocket::new(nonblock))
    }

    /// Create an unbound UDP socket (`socket(AF_INET, SOCK_DGRAM, ...)`).
    pub fn udp(nonblock: bool) -> Self {
        Self::Udp(UdpSocket::new(nonblock))
    }

    fn timeouts(&self) -> &SpinNoIrq<SocketTimeouts> {
        match self {
            Self::Tcp(socket) => &socket.timeouts,
            Self::Udp(socket) => &socket.timeouts,
        }
    }

    /// Add this socket to the current process's descriptor table.
    ///
    /// `flags` are the descriptor flags requested at creation time
    /// (`SOCK_CLOEXEC` / `SOCK_NONBLOCK`); they are stored with the descriptor
    /// so that `execve()` can honour `CLOEXEC` and `fcntl(F_GETFL)` can report
    /// `O_NONBLOCK`.
    pub fn add_to_fd_table(self, flags: u32) -> AxResult<usize> {
        let pcb = crate::task::current_pcb();
        let pcb_guard = pcb.lock();
        let mut fd_table = pcb_guard.fd_table.lock();
        let fd = fd_table.alloc_net_fd(pcb_guard.nofile_limit()).ok_or(linux_err(LinuxError::EMFILE))?;
        fd_table.set_socket(fd, Arc::new(self), flags);
        Ok(fd)
    }

    /// Look up a socket by descriptor.
    pub fn from_fd(fd: usize) -> AxResult<Arc<Socket>> {
        let pcb = crate::task::current_pcb();
        let guard = pcb.lock();
        let table = guard.fd_table.lock();
        if let Some(socket) = table.get_socket(fd) {
            return Ok(Arc::clone(socket));
        }
        if table.get(fd).is_some() {
            return Err(linux_err(LinuxError::ENOTSOCK));
        }
        Err(AxError::BadFileDescriptor)
    }

    /// Legacy two-bit readiness for callers that use neither errors nor hangup.
    pub fn poll_state(&self) -> (bool, bool) {
        self.poll().map_or((false, false), |state| (state.readable, state.writable))
    }

    pub(crate) fn poll(&self) -> AxResult<SocketPoll> {
        match self {
            Self::Tcp(socket) => socket.poll(),
            Self::Udp(socket) => socket.poll(),
        }
    }

    /// Pair readiness with the epochs that were current during the sample.
    /// An unstable sample leaves the caller's edge history intact.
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
            Self::Tcp(socket) => api::ax_tcp_readiness_epochs(&socket.handle),
            Self::Udp(socket) => api::ax_udp_readiness_epochs(&socket.handle),
        }
    }

    /// Push `O_NONBLOCK` down to the socket object.
    pub fn set_nonblocking(&self, nonblocking: bool) -> AxResult<()> {
        match self {
            Socket::Tcp(s) => s.set_nonblocking(nonblocking),
            Socket::Udp(s) => s.set_nonblocking(nonblocking),
        }
    }

    /// The `O_NONBLOCK` state as last set through `socket()`/`fcntl()`.
    pub fn is_nonblocking(&self) -> bool {
        match self {
            Socket::Tcp(s) => s.is_nonblocking(),
            Socket::Udp(s) => s.is_nonblocking(),
        }
    }

    /// `IPPROTO_TCP` or `IPPROTO_UDP`, for `getsockopt(SO_PROTOCOL)`.
    pub fn protocol(&self) -> usize {
        match self {
            Socket::Tcp(_) => IPPROTO_TCP,
            Socket::Udp(_) => IPPROTO_UDP,
        }
    }

    /// `SOCK_STREAM` or `SOCK_DGRAM`, for `getsockopt(SO_TYPE)`.
    pub fn sock_type(&self) -> usize {
        match self {
            Socket::Tcp(_) => SOCK_STREAM,
            Socket::Udp(_) => SOCK_DGRAM,
        }
    }

    /// `read(2)` on a socket is `recv(2)` without flags.
    pub fn recv(&self, buf: &mut [u8]) -> AxResult<usize> {
        match self {
            Socket::Tcp(s) => s.recv(buf, false),
            Socket::Udp(s) => s.recv(buf),
        }
    }

    /// `write(2)` on a socket is `send(2)` without flags.
    pub fn send(&self, buf: &[u8]) -> AxResult<usize> {
        match self {
            Socket::Tcp(s) => s.send(buf, false),
            Socket::Udp(s) => s.send(buf),
        }
    }
}

/// The socket behind `fd`, if `fd` is a network descriptor.
pub fn socket_of(fd: usize) -> Option<Arc<Socket>> {
    let pcb = crate::task::current_pcb();
    let guard = pcb.lock();
    guard.fd_table.lock().get_socket(fd).cloned()
}

/// Build the `AxError` that carries an exact Linux errno.
#[inline]
fn linux_err(e: LinuxError) -> AxError {
    crate::uaccess::linux_errcode(e)
}

// ============================================================
// TCP
// ============================================================

fn socket_interrupted() -> bool {
    crate::task::pending_group_exit_code().is_some() || crate::task::has_interrupting_signal()
}

fn socket_deadline(timeout: Option<Duration>) -> Option<Duration> {
    timeout.map(|timeout| axhal::time::monotonic_time().saturating_add(timeout))
}

fn socket_deadline_expired(deadline: Option<Duration>) -> bool {
    deadline.is_some_and(|deadline| axhal::time::monotonic_time() >= deadline)
}

fn wait_for_socket<T>(
    nonblocking: bool,
    timeout: Option<Duration>,
    mut attempt: impl FnMut() -> AxResult<T>,
) -> AxResult<T> {
    if nonblocking {
        return attempt();
    }
    let deadline = socket_deadline(timeout);
    loop {
        match attempt() {
            Err(AxError::WouldBlock) => {
                if socket_deadline_expired(deadline) {
                    return Err(AxError::WouldBlock);
                }
                // The network attempt releases its guards before checking signals.
                if socket_interrupted() {
                    return Err(linux_err(LinuxError::EINTR));
                }
                axtask::yield_now();
            }
            result => return result,
        }
    }
}

/// A TCP descriptor uses one axnet handle from socket through bind and connect.
pub struct TcpSocket {
    handle: AxTcpSocketHandle,
    timeouts: SpinNoIrq<SocketTimeouts>,
    read_shut: AtomicBool,
    full_shut: AtomicBool,
}

impl TcpSocket {
    fn new(nonblocking: bool) -> Self {
        Self::from_handle(api::ax_tcp_socket(), nonblocking, SocketTimeouts::default())
    }

    fn from_handle(handle: AxTcpSocketHandle, nonblocking: bool, timeouts: SocketTimeouts) -> Self {
        let _ = api::ax_tcp_set_nonblocking(&handle, nonblocking);
        Self {
            handle,
            timeouts: SpinNoIrq::new(timeouts),
            read_shut: AtomicBool::new(false),
            full_shut: AtomicBool::new(false),
        }
    }

    fn is_nonblocking(&self) -> bool {
        api::ax_tcp_is_nonblocking(&self.handle)
    }

    fn set_nonblocking(&self, nonblocking: bool) -> AxResult<()> {
        api::ax_tcp_set_nonblocking(&self.handle, nonblocking).map_err(AxError::from)
    }

    fn poll(&self) -> AxResult<SocketPoll> {
        if self.full_shut.load(Ordering::Acquire) {
            return Ok(SocketPoll { readable: true, writable: false, error: false, hung_up: true, read_closed: true });
        }
        let (state, error, hung_up) = api::ax_tcp_poll_with_connect_status(&self.handle)?;
        Ok(SocketPoll {
            readable: state.readable || self.read_shut.load(Ordering::Acquire),
            writable: state.writable,
            error,
            hung_up,
            read_closed: self.read_shut.load(Ordering::Acquire) || api::ax_tcp_peer_read_closed(&self.handle),
        })
    }

    fn bind(&self, addr: SocketAddr) -> AxResult<()> {
        if self.full_shut.load(Ordering::Acquire) {
            return Err(AxError::InvalidInput);
        }
        api::ax_tcp_bind(&self.handle, addr)
            .map_err(AxError::from)
            .map_err(bind_error)
    }

    fn listen(&self, backlog: usize) -> AxResult<()> {
        if self.full_shut.load(Ordering::Acquire) {
            return Err(AxError::InvalidInput);
        }
        api::ax_tcp_listen(&self.handle, backlog).map_err(AxError::from)
    }

    fn accept(&self, nonblocking: bool) -> AxResult<(Self, SocketAddr)> {
        let timeout = self.timeouts.lock().receive;
        let (handle, peer) = wait_for_socket(self.is_nonblocking(), timeout, || {
            api::ax_tcp_try_accept(&self.handle).map_err(AxError::from)
        })?;
        let timeouts = *self.timeouts.lock();
        Ok((Self::from_handle(handle, nonblocking, timeouts), peer))
    }

    fn connect(&self, addr: SocketAddr) -> AxResult<()> {
        if self.full_shut.load(Ordering::Acquire) {
            return Err(AxError::InvalidInput);
        }
        let timeout = self.timeouts.lock().send;
        let deadline = socket_deadline(timeout);
        let mut check_wait = || {
            if socket_deadline_expired(deadline) {
                Err(ArceosError::InProgress)
            } else if socket_interrupted() {
                Err(ArceosError::Interrupted)
            } else {
                Ok(())
            }
        };
        api::ax_tcp_connect_with_wait(&self.handle, addr, &mut check_wait)
            .map_err(AxError::from)
            .map_err(|error| {
                if error == AxError::ResourceBusy {
                    linux_err(LinuxError::EALREADY)
                } else {
                    error
                }
            })
    }

    fn send(&self, buf: &[u8], force_nonblocking: bool) -> AxResult<usize> {
        let nonblocking = force_nonblocking || self.is_nonblocking();
        let timeout = self.timeouts.lock().send;
        let mut sent = 0;
        let result = wait_for_socket(nonblocking, timeout, || {
            if self.full_shut.load(Ordering::Acquire) {
                return Err(AxError::BrokenPipe);
            }
            sent += api::ax_tcp_try_send(&self.handle, &buf[sent..])?;
            if nonblocking || sent == buf.len() {
                Ok(sent)
            } else {
                // Keep the same deadline while waiting for buffer space.
                Err(AxError::WouldBlock)
            }
        });
        // Preserve progress if the socket times out, closes or is interrupted.
        if sent != 0 { Ok(sent) } else { result }
    }

    fn recv(&self, buf: &mut [u8], force_nonblocking: bool) -> AxResult<usize> {
        let timeout = self.timeouts.lock().receive;
        wait_for_socket(force_nonblocking || self.is_nonblocking(), timeout, || {
            if buf.is_empty() || self.read_shut.load(Ordering::Acquire) {
                return Ok(0);
            }
            api::ax_tcp_try_recv(&self.handle, buf).map_err(AxError::from)
        })
    }

    fn shutdown(&self, how: usize) -> AxResult<()> {
        match how {
            SHUT_RD => self.read_shut.store(true, Ordering::Release),
            SHUT_WR => api::ax_tcp_shutdown_write(&self.handle)?,
            SHUT_RDWR => {
                api::ax_tcp_shutdown(&self.handle)?;
                self.read_shut.store(true, Ordering::Release);
                self.full_shut.store(true, Ordering::Release);
            }
            _ => return Err(AxError::InvalidInput),
        }
        Ok(())
    }

    fn local_addr(&self) -> Option<SocketAddr> {
        api::ax_tcp_socket_addr(&self.handle).ok()
    }

    fn peer_addr(&self) -> Option<SocketAddr> {
        if self.full_shut.load(Ordering::Acquire) {
            return None;
        }
        api::ax_tcp_peer_addr(&self.handle).ok()
    }

    fn is_listener(&self) -> bool {
        !self.full_shut.load(Ordering::Acquire) && api::ax_tcp_is_listening(&self.handle)
    }

    fn set_nodelay(&self, nodelay: bool) -> AxResult<()> {
        api::ax_tcp_set_nodelay(&self.handle, nodelay).map_err(AxError::from)
    }

    fn nodelay(&self) -> AxResult<bool> {
        api::ax_tcp_nodelay(&self.handle).map_err(AxError::from)
    }
}

// ============================================================
// UDP
// ============================================================

/// A UDP descriptor retains its axnet handle across peer changes.
pub struct UdpSocket {
    handle: AxUdpSocketHandle,
    timeouts: SpinNoIrq<SocketTimeouts>,
}

impl UdpSocket {
    fn new(nonblocking: bool) -> Self {
        let handle = api::ax_udp_socket();
        let _ = api::ax_udp_set_nonblocking(&handle, nonblocking);
        Self {
            handle,
            timeouts: SpinNoIrq::new(SocketTimeouts::default()),
        }
    }

    fn is_nonblocking(&self) -> bool {
        api::ax_udp_is_nonblocking(&self.handle)
    }

    fn set_nonblocking(&self, nonblocking: bool) -> AxResult<()> {
        api::ax_udp_set_nonblocking(&self.handle, nonblocking).map_err(AxError::from)
    }

    fn poll(&self) -> AxResult<SocketPoll> {
        let state = api::ax_udp_poll(&self.handle)?;
        Ok(SocketPoll {
            readable: state.readable,
            writable: state.writable,
            error: false,
            hung_up: false,
            read_closed: false,
        })
    }

    fn bind(&self, addr: SocketAddr) -> AxResult<()> {
        api::ax_udp_bind(&self.handle, addr)
            .map_err(AxError::from)
            .map_err(bind_error)
    }

    fn autobind(&self) -> AxResult<()> {
        if self.local_addr().is_none() {
            if let Err(error) = self.bind(UNSPECIFIED_ADDR) {
                // A descriptor alias may have bound the socket in the meantime.
                if self.local_addr().is_none() {
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    fn send_datagram(
        &self,
        buf: &[u8],
        peer: Option<SocketAddr>,
        force_nonblocking: bool,
    ) -> AxResult<usize> {
        if peer.is_some() {
            self.autobind()?;
        }
        let timeout = self.timeouts.lock().send;
        wait_for_socket(force_nonblocking || self.is_nonblocking(), timeout, || match peer {
            Some(addr) => api::ax_udp_try_send_to(&self.handle, buf, addr).map_err(AxError::from),
            None => api::ax_udp_try_send(&self.handle, buf).map_err(AxError::from),
        })
    }

    pub(crate) fn send(&self, buf: &[u8]) -> AxResult<usize> {
        self.send_datagram(buf, None, false)
    }

    pub(crate) fn recv_from(&self, buf: &mut [u8]) -> AxResult<(usize, SocketAddr)> {
        self.receive_datagram(buf, false, false)
    }

    fn receive_datagram(
        &self,
        buf: &mut [u8],
        peek: bool,
        force_nonblocking: bool,
    ) -> AxResult<(usize, SocketAddr)> {
        self.autobind()?;
        let timeout = self.timeouts.lock().receive;
        wait_for_socket(force_nonblocking || self.is_nonblocking(), timeout, || {
            api::ax_udp_try_recv_from(&self.handle, buf, peek).map_err(AxError::from)
        })
    }

    fn recv(&self, buf: &mut [u8]) -> AxResult<usize> {
        self.recv_from(buf).map(|(len, _)| len)
    }

    fn local_addr(&self) -> Option<SocketAddr> {
        api::ax_udp_socket_addr(&self.handle).ok()
    }

    fn peer_addr(&self) -> Option<SocketAddr> {
        api::ax_udp_peer_addr(&self.handle).ok()
    }

    fn connect(&self, addr: SocketAddr) -> AxResult<()> {
        api::ax_udp_connect(&self.handle, addr).map_err(AxError::from)
    }

    fn shutdown(&self, how: usize) -> AxResult<()> {
        if how > SHUT_RDWR {
            return Err(AxError::InvalidInput);
        }
        Ok(())
    }
}

fn bind_error(error: AxError) -> AxError {
    if error == AxError::NoSuchDevice {
        linux_err(LinuxError::EADDRNOTAVAIL)
    } else {
        error
    }
}

// ============================================================
// User memory and sockaddr marshalling
// ============================================================

/// Copy `len` bytes of user memory into kernel space (`EFAULT` if unmapped).
fn read_user(ptr: usize, len: usize) -> AxResult<Vec<u8>> {
    let pcb = crate::task::current_pcb();
    let guard = pcb.lock();
    crate::uaccess::copy_from_user(&guard.aspace.lock(), ptr, len)
}

/// Copy `data` into user memory (`EFAULT` if unmapped).
fn write_user(ptr: usize, data: &[u8]) -> AxResult<()> {
    let pcb = crate::task::current_pcb();
    let guard = pcb.lock();
    crate::uaccess::copy_to_user(&mut guard.aspace.lock(), ptr, data)
}

/// Read a `struct sockaddr_in` from user memory.
///
/// ```text
///   u16 sin_family   (native endian)
///   u16 sin_port     (network byte order)
///   u32 sin_addr     (network byte order)
///   u8  sin_zero[8]
/// ```
fn read_sockaddr(addr: usize, addrlen: usize) -> AxResult<SocketAddr> {
    if addr == 0 {
        return Err(linux_err(LinuxError::EFAULT));
    }
    // Only ever look at the first 16 bytes; `addrlen` must still cover them.
    if addrlen < SOCKADDR_IN_SIZE {
        return Err(linux_err(LinuxError::EINVAL));
    }
    let buf = read_user(addr, SOCKADDR_IN_SIZE)?;
    let family = u16::from_ne_bytes([buf[0], buf[1]]);
    if family != AF_INET as u16 {
        // `AF_INET6` sockets are not served: the stack has no IPv6 listen path.
        return Err(linux_err(LinuxError::EAFNOSUPPORT));
    }
    let port = u16::from_be_bytes([buf[2], buf[3]]);
    let ip = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
    Ok(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::from(ip), port)))
}

/// Marshal `addr` into a `struct sockaddr_in`, writing at most `cap` bytes.
fn write_sockaddr(addr_ptr: usize, cap: usize, addr: SocketAddr) -> AxResult<()> {
    // Only IPv4 addresses can appear here: the stack never reports an IPv6
    // endpoint, because it never accepts an IPv6 connection.
    let SocketAddr::V4(v4) = addr else {
        return Ok(());
    };
    let mut buf = [0u8; SOCKADDR_IN_SIZE];
    buf[0..2].copy_from_slice(&(AF_INET as u16).to_ne_bytes());
    buf[2..4].copy_from_slice(&v4.port().to_be_bytes());
    buf[4..8].copy_from_slice(&u32::from(*v4.ip()).to_be_bytes());
    // sin_zero stays zeroed.

    let len = cap.min(SOCKADDR_IN_SIZE);
    if len > 0 {
        write_user(addr_ptr, &buf[..len])?;
    }
    Ok(())
}

/// The `(struct sockaddr *, socklen_t *)` pair used by `getsockname`,
/// `getpeername`, `accept` and `recvfrom`.
///
/// `*addrlen` is an in/out parameter: it caps how much is written, and it is
/// updated to the real `sizeof(struct sockaddr_in)` afterwards. A `NULL`
/// address pointer means "the caller does not want the address" and is legal.
fn write_sockaddr_out(
    addr_ptr: usize,
    addrlen_ptr: usize,
    addr: Option<SocketAddr>,
) -> AxResult<()> {
    let Some(addr) = addr else {
        return Ok(());
    };
    if addr_ptr == 0 {
        return Ok(());
    }
    let cap = if addrlen_ptr != 0 {
        let raw = read_user(addrlen_ptr, 4)?;
        u32::from_le_bytes(raw[..4].try_into().unwrap()) as usize
    } else {
        SOCKADDR_IN_SIZE
    };
    write_sockaddr(addr_ptr, cap, addr)?;
    if addrlen_ptr != 0 {
        write_user(addrlen_ptr, &(SOCKADDR_IN_SIZE as u32).to_le_bytes())?;
    }
    Ok(())
}


// ============================================================
// msghdr / iovec
// ============================================================

/// A `struct msghdr` copied out of user memory.
struct MsgHdr {
    name: usize,
    namelen: usize,
    iov: usize,
    iovlen: usize,
    control: usize,
    controllen: usize,
}

/// Read a `struct msghdr`. The layout on a 64-bit target is:
///
/// ```text
///   0   void         *msg_name
///   8   socklen_t     msg_namelen     (+ 4 bytes padding)
///   16  struct iovec *msg_iov
///   24  size_t        msg_iovlen
///   32  void         *msg_control
///   40  size_t        msg_controllen
///   48  int           msg_flags       (+ 4 bytes padding)
/// ```
fn read_msghdr(msg_ptr: usize) -> AxResult<MsgHdr> {
    if msg_ptr == 0 {
        return Err(linux_err(LinuxError::EFAULT));
    }
    let raw = read_user(msg_ptr, MSGHDR_SIZE)?;
    let word = |off: usize| u64::from_le_bytes(raw[off..off + 8].try_into().unwrap()) as usize;
    Ok(MsgHdr {
        name: word(0),
        namelen: u32::from_le_bytes(raw[8..12].try_into().unwrap()) as usize,
        iov: word(16),
        iovlen: word(24),
        control: word(32),
        controllen: word(40),
    })
}

/// Read the `(base, len)` pairs of an `iovec` array.
///
/// The total length is capped at `MAX_RW_COUNT` so that a bogus `iovlen` cannot
/// drive a huge allocation; oversize requests fail with `EMSGSIZE`, like a
/// message that cannot be sent atomically.
fn read_iovecs(iov: usize, iovlen: usize) -> AxResult<Vec<(usize, usize)>> {
    if iovlen == 0 {
        return Ok(Vec::new());
    }
    if iovlen > crate::uaccess::IOV_MAX {
        return Err(linux_err(LinuxError::EINVAL));
    }
    if iov == 0 {
        return Err(linux_err(LinuxError::EFAULT));
    }
    let raw = read_user(iov, iovlen * IOVEC_SIZE)?;
    let mut out = Vec::with_capacity(iovlen);
    let mut total = 0usize;
    for chunk in raw.chunks_exact(IOVEC_SIZE) {
        let base = usize::from_le_bytes(chunk[0..8].try_into().unwrap());
        let len = usize::from_le_bytes(chunk[8..16].try_into().unwrap());
        total = total.checked_add(len).ok_or(linux_err(LinuxError::EMSGSIZE))?;
        if total > crate::uaccess::MAX_RW_COUNT {
            return Err(linux_err(LinuxError::EMSGSIZE));
        }
        out.push((base, len));
    }
    Ok(out)
}

/// Read an `int`-sized socket option value.
fn read_optval_int(optval: usize, optlen: usize) -> AxResult<i32> {
    if optlen < 4 {
        return Err(linux_err(LinuxError::EINVAL));
    }
    let raw = read_user(optval, 4)?;
    Ok(i32::from_le_bytes(raw[..4].try_into().unwrap()))
}

fn read_socket_timeout(optval: usize, optlen: usize) -> AxResult<Option<Duration>> {
    if (optlen as i32) < TIMEVAL_SIZE as i32 {
        return Err(AxError::InvalidInput);
    }
    let raw = read_user(optval, TIMEVAL_SIZE)?;
    let seconds = i64::from_ne_bytes(raw[..8].try_into().unwrap());
    let micros = i64::from_ne_bytes(raw[8..].try_into().unwrap());
    if !(0..1_000_000).contains(&micros) {
        return Err(linux_err(LinuxError::EDOM));
    }
    if seconds < 0 {
        return Ok(Some(Duration::ZERO));
    }

    // Linux rounds finite socket timeouts up to a tick and uses an infinite
    // timeout for zero or values outside its signed tick range.
    let ticks_per_second = axconfig::TICKS_PER_SEC as u64;
    let seconds = seconds as u64;
    if (seconds == 0 && micros == 0) || seconds >= i64::MAX as u64 / ticks_per_second - 1 {
        return Ok(None);
    }
    let micros_per_tick = 1_000_000 / ticks_per_second;
    let micros = (micros as u64).div_ceil(micros_per_tick) * micros_per_tick;
    Ok(Some(Duration::from_secs(seconds) + Duration::from_micros(micros)))
}

fn write_socket_timeout(optval: usize, optlen: usize, timeout: Option<Duration>) -> AxResult<()> {
    let timeout = timeout.unwrap_or_default();
    let mut value = [0; TIMEVAL_SIZE];
    value[..8].copy_from_slice(&(timeout.as_secs() as i64).to_ne_bytes());
    value[8..].copy_from_slice(&i64::from(timeout.subsec_micros()).to_ne_bytes());
    write_optval(optval, optlen, &value)
}

/// Write a socket option value back, honouring `socklen_t *optlen` as an in/out
/// parameter: it caps how much is written and is updated to what was written.
fn write_optval(optval: usize, optlen_ptr: usize, value: &[u8]) -> AxResult<()> {
    let raw = read_user(optlen_ptr, 4)?;
    let cap = i32::from_ne_bytes(raw[..4].try_into().unwrap());
    if cap < 0 {
        return Err(AxError::InvalidInput);
    }
    let n = (cap as usize).min(value.len());
    if n > 0 {
        write_user(optval, &value[..n])?;
    }
    write_user(optlen_ptr, &(n as i32).to_ne_bytes())?;
    Ok(())
}

/// Values reported by `getsockopt(SO_SNDBUF/SO_RCVBUF)`: `axnet` sizes both the
/// TCP and the UDP buffers to 64 KiB when the socket is created.
pub(crate) const SOCKET_BUFFER_CAPACITY: usize = 64 * 1024;



// ============================================================
// socket / bind / listen / accept / connect
// ============================================================

/// `socket(2)`: allocate a descriptor for an *unbound* socket.
///
/// `socktype` may carry `SOCK_CLOEXEC` / `SOCK_NONBLOCK` on top of the socket
/// type. Those bits describe the descriptor, not the protocol, so they are
/// stripped before matching and then recorded both in the fd table (`CLOEXEC`
/// for `execve()`, `NONBLOCK` for `fcntl(F_GETFL)`) and in the socket itself, so
/// that even the first `accept()`/`recv()` honours them.
pub fn sys_socket(domain: usize, socktype: usize, protocol: usize) -> AxResult<isize> {
    axlog::debug!(
        "sys_socket <= domain={}, socktype={:#o}, protocol={}",
        domain,
        socktype,
        protocol
    );

    let nonblock = socktype & SOCK_NONBLOCK != 0;
    let cloexec = socktype & SOCK_CLOEXEC != 0;
    let sock_type = socktype & !(SOCK_NONBLOCK | SOCK_CLOEXEC);

    if domain != AF_INET {
        // `AF_UNIX` exists only as connected pairs (see `socketpair`), and this
        // stack has no IPv6 listen path at all.
        return Err(linux_err(LinuxError::EAFNOSUPPORT));
    }

    let socket = match (sock_type, protocol) {
        (SOCK_STREAM, 0) | (SOCK_STREAM, IPPROTO_TCP) => Socket::tcp(nonblock),
        (SOCK_DGRAM, 0) | (SOCK_DGRAM, IPPROTO_UDP) => Socket::udp(nonblock),
        // `SOCK_RAW` and every other combination has no BSD-level support here.
        _ => return Err(linux_err(LinuxError::EPROTONOSUPPORT)),
    };

    let mut flags = O_RDWR;
    if cloexec {
        flags |= SOCK_CLOEXEC as u32;
    }
    if nonblock {
        flags |= SOCK_NONBLOCK as u32;
    }
    socket.add_to_fd_table(flags).map(|fd| fd as isize)
}

/// `bind(2)`: give the socket the address it should serve or send from.
pub fn sys_bind(fd: usize, addr_ptr: usize, addrlen: usize) -> AxResult<isize> {
    let socket = Socket::from_fd(fd)?;
    let addr = read_sockaddr(addr_ptr, addrlen)?;
    match &*socket {
        Socket::Tcp(s) => s.bind(addr)?,
        Socket::Udp(s) => s.bind(addr)?,
    }
    Ok(0)
}

/// `listen(2)`: turn a bound TCP socket into a listener.
pub fn sys_listen(fd: usize, backlog: usize) -> AxResult<isize> {
    match &*Socket::from_fd(fd)? {
        Socket::Tcp(s) => s.listen(backlog)?,
        Socket::Udp(_) => return Err(linux_err(LinuxError::EOPNOTSUPP)),
    }
    Ok(0)
}

/// `accept(2)` -- the same as `accept4` with no flags.
pub fn sys_accept(fd: usize, addr_ptr: usize, addrlen_ptr: usize) -> AxResult<isize> {
    sys_accept4(fd, addr_ptr, addrlen_ptr, 0)
}

/// `accept4(2)`: take the next established connection off the listening socket.
///
/// `flags` may contain `SOCK_CLOEXEC` / `SOCK_NONBLOCK`; they apply to the
/// **new** descriptor only, while whether this call blocks is decided by the
/// listening socket's own `O_NONBLOCK`.
pub fn sys_accept4(
    fd: usize,
    addr_ptr: usize,
    addrlen_ptr: usize,
    flags: usize,
) -> AxResult<isize> {
    if flags & !(SOCK_CLOEXEC | SOCK_NONBLOCK) != 0 {
        return Err(AxError::InvalidInput);
    }
    let nonblock = flags & SOCK_NONBLOCK != 0;
    let (stream, peer) = match &*Socket::from_fd(fd)? {
        Socket::Tcp(s) => s.accept(nonblock)?,
        Socket::Udp(_) => return Err(linux_err(LinuxError::EOPNOTSUPP)),
    };

    let mut new_flags = O_RDWR;
    if flags & SOCK_CLOEXEC != 0 {
        new_flags |= SOCK_CLOEXEC as u32;
    }
    if nonblock {
        new_flags |= SOCK_NONBLOCK as u32;
    }

    let new_fd = Socket::Tcp(stream).add_to_fd_table(new_flags)?;

    // The peer address is written *after* the descriptor exists, so that a bad
    // `addr_ptr` cannot silently consume a connection; on failure the new
    // descriptor is dropped again, exactly like Linux releases the accepted
    // socket when `move_addr_to_user` fails.
    if let Err(e) = write_sockaddr_out(addr_ptr, addrlen_ptr, Some(peer)) {
        let pcb = crate::task::current_pcb();
        let guard = pcb.lock();
        let _ = guard.fd_table.lock().close(new_fd);
        return Err(e);
    }
    Ok(new_fd as isize)
}

/// `connect(2)`: connect a TCP socket, or record the peer of a UDP socket.
pub fn sys_connect(fd: usize, addr_ptr: usize, addrlen: usize) -> AxResult<isize> {
    let socket = Socket::from_fd(fd)?;
    let addr = read_sockaddr(addr_ptr, addrlen)?;
    match &*socket {
        Socket::Tcp(s) => s.connect(addr)?,
        Socket::Udp(s) => s.connect(addr)?,
    }
    Ok(0)
}

// ============================================================
// send / recv families
// ============================================================

struct UnixDatagram {
    rx: Arc<MemPipe>,
    tx: Arc<MemPipe>,
    status: u32,
    // A blocked send/receive keeps the open endpoint alive across a concurrent close.
    _open_status: Arc<crate::process::OpenFileStatus>,
}

enum MessageSocket {
    Network(Arc<Socket>),
    Datagram(UnixDatagram),
}

impl MessageSocket {
    fn from_fd(fd: usize) -> AxResult<Self> {
        let pcb = crate::task::current_pcb();
        let guard = pcb.lock();
        let table = guard.fd_table.lock();
        if let Some(socket) = table.get_socket(fd) { return Ok(Self::Network(socket.clone())); }
        let entry = table.get(fd).ok_or(AxError::BadFileDescriptor)?;
        match &entry.kind {
            FdKind::SocketPair { rx, tx } if rx.datagrams.is_some() =>
                Ok(Self::Datagram(UnixDatagram {
                    rx: rx.clone(), tx: tx.clone(), status: entry.effective_flags(),
                    _open_status: entry.open_status.clone(),
                })),
            _ => Err(linux_err(LinuxError::ENOTSOCK)),
        }
    }

    fn check_send_len(&self, len: usize) -> AxResult<()> {
        if let Self::Datagram(pair) = self {
            let tx = &pair.tx;
            tx.datagrams.as_ref().unwrap().check_send_len(tx.capacity(), len)?;
        }
        Ok(())
    }
}

fn datagram_pair(fd: usize) -> Option<UnixDatagram> {
    match MessageSocket::from_fd(fd).ok()? {
        MessageSocket::Datagram(pair) => Some(pair),
        MessageSocket::Network(_) => None,
    }
}

fn unnamed_unix_address(addr_ptr: usize, len_ptr: usize) -> AxResult<isize> {
    let raw = read_user(len_ptr, 4)?;
    let cap = i32::from_ne_bytes(raw[..4].try_into().unwrap());
    if cap < 0 { return Err(AxError::InvalidInput); }
    let family = (AF_UNIX as u16).to_ne_bytes();
    if cap > 0 { write_user(addr_ptr, &family[..family.len().min(cap as usize)])?; }
    write_user(len_ptr, &(family.len() as u32).to_ne_bytes())?;
    Ok(0)
}

fn recv_return_len(flags: usize, copied: usize, full: usize) -> usize {
    if flags & MSG_TRUNC != 0 { full } else { copied }
}

/// Common tail of `send(2)`, `sendto(2)` and `sendmsg(2)`.
fn send_bytes(
    endpoint: MessageSocket,
    buf: &[u8],
    flags: usize,
    addr_ptr: usize,
    addrlen: usize,
) -> AxResult<isize> {
    if flags & MSG_OOB != 0 {
        // smoltcp has no TCP urgent-pointer handling, so urgent data cannot be
        // sent at all.
        return Err(linux_err(LinuxError::EOPNOTSUPP));
    }
    let socket = match endpoint {
        MessageSocket::Network(socket) => socket,
        MessageSocket::Datagram(pair) => {
            let (tx, status) = (&pair.tx, pair.status);
            if addr_ptr != 0 && addrlen != 0 { return Err(linux_err(LinuxError::EISCONN)); }
            let status = if flags & MSG_DONTWAIT != 0 { status | crate::process::O_NONBLOCK } else { status };
            return Ok(tx.datagrams.as_ref().unwrap().send(tx, status, buf)? as isize);
        }
    };
    let nonblocking = flags & MSG_DONTWAIT != 0;
    let sent = match &*socket {
        Socket::Tcp(s) => {
            if addr_ptr != 0 {
                // `sendto` on an established connection must not name a peer.
                return Err(AxError::from(axerrno::AxErrorKind::AlreadyConnected));
            }
            s.send(buf, nonblocking)?
        }
        Socket::Udp(s) => {
            let peer = if addr_ptr != 0 {
                Some(read_sockaddr(addr_ptr, addrlen)?)
            } else {
                if s.peer_addr().is_none() {
                    return Err(linux_err(LinuxError::EDESTADDRREQ));
                }
                None
            };
            s.send_datagram(buf, peer, nonblocking)?
        }
    };
    Ok(sent as isize)
}

/// Common front half of `recv(2)`, `recvfrom(2)` and `recvmsg(2)`.
///
/// Returns the kernel buffer, how many bytes of it are valid, and the peer
/// address (if the socket has one).
fn recv_message(
    fd: usize,
    len: usize,
    flags: usize,
) -> AxResult<(Vec<u8>, usize, Option<SocketAddr>)> {
    if flags & MSG_OOB != 0 {
        return Err(linux_err(LinuxError::EOPNOTSUPP));
    }
    let socket = match MessageSocket::from_fd(fd)? {
        MessageSocket::Network(socket) => socket,
        MessageSocket::Datagram(pair) => {
            let (rx, status) = (&pair.rx, pair.status);
            let status = if flags & MSG_DONTWAIT != 0 { status | crate::process::O_NONBLOCK } else { status };
            let (bytes, full) = rx.datagrams.as_ref().unwrap().receive(rx, status, len, flags & MSG_PEEK != 0)?;
            return Ok((bytes, full, None));
        }
    };
    let mut buf = alloc::vec![0u8; len];
    let peek = flags & MSG_PEEK != 0;
    let nonblocking = flags & MSG_DONTWAIT != 0;
    let (n, peer) = match &*socket {
        Socket::Tcp(s) => {
            if peek {
                // smoltcp's TCP socket can only *consume* data; a real peek
                // would have to keep a copy here. Refuse instead of quietly
                // consuming the bytes the caller wanted to look at.
                return Err(linux_err(LinuxError::EOPNOTSUPP));
            }
            let n = s.recv(&mut buf, nonblocking)?;
            (n, s.peer_addr())
        }
        Socket::Udp(s) => {
            let (n, addr) = s.receive_datagram(&mut buf, peek, nonblocking)?;
            (n, Some(addr))
        }
    };
    buf.truncate(n);
    Ok((buf, n, peer))
}


/// `sendto(2)`; `send(2)` is the same call with a `NULL` address.
pub fn sys_sendto(
    fd: usize,
    buf_ptr: usize,
    len: usize,
    flags: usize,
    addr_ptr: usize,
    addrlen: usize,
) -> AxResult<isize> {
    let len = crate::uaccess::clamp_rw_count(len);
    let socket = MessageSocket::from_fd(fd)?;
    socket.check_send_len(len)?;
    let buf = read_user(buf_ptr, len)?;
    send_bytes(socket, &buf, flags, addr_ptr, addrlen)
}

/// `recvfrom(2)`; `recv(2)` is the same call with a `NULL` address.
pub fn sys_recvfrom(
    fd: usize,
    buf_ptr: usize,
    len: usize,
    flags: usize,
    addr_ptr: usize,
    addrlen_ptr: usize,
) -> AxResult<isize> {
    let len = crate::uaccess::clamp_rw_count(len);
    // Reject an unwritable buffer before blocking and consuming a datagram.
    if len != 0 {
        crate::uaccess::check_user_range(buf_ptr, len)?;
    }

    let (data, full, peer) = recv_message(fd, len, flags)?;
    if !data.is_empty() { write_user(buf_ptr, &data)?; }
    if peer.is_none() && addr_ptr != 0 && datagram_pair(fd).is_some() {
        write_user(addrlen_ptr, &0u32.to_ne_bytes())?;
    } else { write_sockaddr_out(addr_ptr, addrlen_ptr, peer)?; }
    Ok(recv_return_len(flags, data.len(), full) as isize)
}

pub fn sys_send(fd: usize, buf_ptr: usize, len: usize, flags: usize) -> AxResult<isize> {
    sys_sendto(fd, buf_ptr, len, flags, 0, 0)
}

pub fn sys_recv(fd: usize, buf_ptr: usize, len: usize, flags: usize) -> AxResult<isize> {
    sys_recvfrom(fd, buf_ptr, len, flags, 0, 0)
}

/// `sendmsg(2)`: gather the `iovec` array and send it as one message.
pub fn sys_sendmsg(fd: usize, msg_ptr: usize, flags: usize) -> AxResult<isize> {
    let hdr = read_msghdr(msg_ptr)?;
    if hdr.control != 0 && hdr.controllen != 0 {
        // Ancillary data only means something for AF_UNIX sockets
        // (`SCM_RIGHTS`/`SCM_CREDENTIALS`), which this stack does not
        // implement. Dropping it keeps an otherwise valid send working.
        axlog::debug!("sendmsg: ignoring {} bytes of control data", hdr.controllen);
    }
    let iovs = read_iovecs(hdr.iov, hdr.iovlen)?;

    let socket = MessageSocket::from_fd(fd)?;
    let total = iovs.iter().try_fold(0usize, |n, (_, len)| n.checked_add(*len)).ok_or(AxError::InvalidInput)?;
    socket.check_send_len(total)?;
    let mut buf = Vec::new();
    buf.try_reserve_exact(total).map_err(|_| AxError::NoMemory)?;
    for (base, len) in iovs {
        if len == 0 {
            continue;
        }
        buf.extend_from_slice(&read_user(base, len)?);
    }
    send_bytes(socket, &buf, flags, hdr.name, hdr.namelen)
}

/// `recvmsg(2)`: receive one message and scatter it over the `iovec` array.
pub fn sys_recvmsg(fd: usize, msg_ptr: usize, flags: usize) -> AxResult<isize> {
    let hdr = read_msghdr(msg_ptr)?;
    let iovs = read_iovecs(hdr.iov, hdr.iovlen)?;
    let total = iovs.iter().try_fold(0usize, |n, (_, len)| n.checked_add(*len)).ok_or(AxError::InvalidInput)?;
    // Every nonempty destination has to be writable before consuming a datagram.
    for (base, len) in &iovs {
        if *len != 0 {
            crate::uaccess::check_user_range(*base, *len)?;
        }
    }

    let (data, full, peer) = recv_message(fd, total, flags)?;
    let n = data.len();

    let mut off = 0usize;
    for (base, len) in &iovs {
        if off >= n {
            break;
        }
        let take = (*len).min(n - off);
        if take > 0 {
            write_user(*base, &data[off..off + take])?;
            off += take;
        }
    }

    // `msg_name`/`msg_namelen` are in/out fields of the same structure: fill the
    // caller's buffer and then report what was written.
    let mut namelen = 0u32;
    if hdr.name != 0 {
        if let Some(addr) = peer {
            write_sockaddr(hdr.name, hdr.namelen, addr)?;
            namelen = SOCKADDR_IN_SIZE as u32;
        }
    }
    let returned_flags = if n < full { MSG_TRUNC as u32 } else { 0 };
    write_user(msg_ptr + 8, &namelen.to_le_bytes())?;
    write_user(msg_ptr + 40, &0u64.to_le_bytes())?;
    write_user(msg_ptr + 48, &returned_flags.to_le_bytes())?;
    Ok(recv_return_len(flags, n, full) as isize)
}


// ============================================================
// shutdown / getsockname / getpeername
// ============================================================

/// `shutdown(2)`: close one or both directions of a connection.
pub fn sys_shutdown(fd: usize, how: usize) -> AxResult<isize> {
    if let Some(pair) = datagram_pair(fd) {
        let (rx, tx) = (&pair.rx, &pair.tx);
        if how > SHUT_RDWR { return Err(AxError::InvalidInput); }
        if how != SHUT_WR { rx.datagrams.as_ref().unwrap().shutdown(&rx, true); }
        if how != SHUT_RD { tx.datagrams.as_ref().unwrap().shutdown(&tx, false); }
        return Ok(0);
    }
    match &*Socket::from_fd(fd)? {
        Socket::Tcp(s) => s.shutdown(how)?,
        Socket::Udp(s) => s.shutdown(how)?,
    }
    Ok(0)
}

/// `getsockname(2)`: the local address of the socket.
///
/// An unbound socket reports `0.0.0.0:0` rather than failing, which is what a
/// program that prints "listening on ..." expects before `bind()`.
pub fn sys_getsockname(fd: usize, addr_ptr: usize, addrlen_ptr: usize) -> AxResult<isize> {
    if datagram_pair(fd).is_some() { return unnamed_unix_address(addr_ptr, addrlen_ptr); }
    let socket = Socket::from_fd(fd)?;
    let local = match &*socket {
        Socket::Tcp(s) => s.local_addr(),
        Socket::Udp(s) => s.local_addr(),
    };
    write_sockaddr_out(addr_ptr, addrlen_ptr, local.or(Some(UNSPECIFIED_ADDR)))?;
    Ok(0)
}

/// `getpeername(2)`: the address of the other end; `ENOTCONN` when there is
/// none, like Linux.
pub fn sys_getpeername(fd: usize, addr_ptr: usize, addrlen_ptr: usize) -> AxResult<isize> {
    if datagram_pair(fd).is_some() { return unnamed_unix_address(addr_ptr, addrlen_ptr); }
    let socket = Socket::from_fd(fd)?;
    let peer = match &*socket {
        Socket::Tcp(s) => s.peer_addr(),
        Socket::Udp(s) => s.peer_addr(),
    };
    let Some(peer) = peer else {
        return Err(AxError::from(axerrno::AxErrorKind::NotConnected));
    };
    write_sockaddr_out(addr_ptr, addrlen_ptr, Some(peer))?;
    Ok(0)
}

// ============================================================
// setsockopt / getsockopt
// ============================================================

/// `setsockopt(2)`.
///
/// IPv4 timeout options apply to blocking socket waits. UDP `SO_REUSEADDR`
/// controls overlapping IPv4 binds.
pub fn sys_setsockopt(
    fd: usize,
    level: usize,
    optname: usize,
    optval_ptr: usize,
    optlen: usize,
) -> AxResult<isize> {
    if let Some(pair) = datagram_pair(fd) {
        let (rx, tx) = (&pair.rx, &pair.tx);
        if level != SOL_SOCKET || !matches!(optname, SO_RCVBUF | SO_SNDBUF) {
            return Err(linux_err(LinuxError::ENOPROTOOPT));
        }
        let value = read_optval_int(optval_ptr, optlen)?;
        let pipe = if optname == SO_RCVBUF { rx } else { tx };
        pipe.datagrams.as_ref().unwrap().set_buffer_size(&pipe, value, optname == SO_RCVBUF);
        return Ok(0);
    }
    let socket = Socket::from_fd(fd)?;
    match level {
        SOL_SOCKET => match optname {
            SO_REUSEADDR => {
                let enabled = read_optval_int(optval_ptr, optlen)? != 0;
                if let Socket::Udp(socket) = &*socket {
                    api::ax_udp_set_reuse_addr(&socket.handle, enabled)?;
                }
                Ok(0)
            }
            SO_RCVTIMEO | SO_RCVTIMEO_NEW | SO_SNDTIMEO | SO_SNDTIMEO_NEW => {
                let timeout = read_socket_timeout(optval_ptr, optlen)?;
                let mut timeouts = socket.timeouts().lock();
                if matches!(optname, SO_RCVTIMEO | SO_RCVTIMEO_NEW) {
                    timeouts.receive = timeout;
                } else {
                    timeouts.send = timeout;
                }
                Ok(0)
            }
            SO_REUSEPORT | SO_KEEPALIVE | SO_RCVBUF | SO_SNDBUF | SO_LINGER => Ok(0),
            _ => Err(linux_err(LinuxError::ENOPROTOOPT)),
        },
        IPPROTO_TCP => match optname {
            TCP_NODELAY => {
                let on = read_optval_int(optval_ptr, optlen)? != 0;
                match &*socket {
                    Socket::Tcp(s) => s.set_nodelay(on)?,
                    Socket::Udp(_) => return Err(linux_err(LinuxError::ENOPROTOOPT)),
                }
                Ok(0)
            }
            _ => Err(linux_err(LinuxError::ENOPROTOOPT)),
        },
        // `IP_TOS`/`IP_TTL`/... are not plumbed to smoltcp; report them as
        // unavailable rather than pretending they worked.
        IPPROTO_IP => Err(linux_err(LinuxError::ENOPROTOOPT)),
        _ => Err(linux_err(LinuxError::ENOPROTOOPT)),
    }
}

/// `getsockopt(2)`.
///
/// Reports sensible constants for the options a program inspects while probing
/// a socket (`SO_TYPE`, `SO_DOMAIN`, `SO_PROTOCOL`, `SO_ACCEPTCONN`,
/// `SO_ERROR`, the buffer sizes, the timeouts and `TCP_NODELAY`).
pub fn sys_getsockopt(
    fd: usize,
    level: usize,
    optname: usize,
    optval_ptr: usize,
    optlen_ptr: usize,
) -> AxResult<isize> {
    if let Some(pair) = datagram_pair(fd) {
        let (rx, tx) = (&pair.rx, &pair.tx);
        if level != SOL_SOCKET { return Err(linux_err(LinuxError::ENOPROTOOPT)); }
        let value = match optname {
            SO_TYPE => SOCK_DGRAM, SO_DOMAIN => AF_UNIX, SO_PROTOCOL | SO_ERROR | SO_ACCEPTCONN => 0,
            SO_SNDBUF => tx.datagrams.as_ref().unwrap().buffer_size(tx.capacity(), false),
            SO_RCVBUF => rx.datagrams.as_ref().unwrap().buffer_size(rx.capacity(), true),
            _ => return Err(linux_err(LinuxError::ENOPROTOOPT)),
        };
        write_optval(optval_ptr, optlen_ptr, &(value as i32).to_ne_bytes())?;
        return Ok(0);
    }
    let socket = Socket::from_fd(fd)?;
    match level {
        SOL_SOCKET => {
            let value = match optname {
                SO_TYPE => socket.sock_type() as u32,
                SO_DOMAIN => AF_INET as u32,
                SO_PROTOCOL => socket.protocol() as u32,
                SO_ERROR => return get_socket_error(&socket, optval_ptr, optlen_ptr),
                SO_ACCEPTCONN => match &*socket {
                    Socket::Tcp(s) => s.is_listener() as u32,
                    Socket::Udp(_) => 0,
                },
                SO_SNDBUF | SO_RCVBUF => SOCKET_BUFFER_CAPACITY as u32,
                SO_REUSEADDR => match &*socket {
                    Socket::Tcp(_) => 0,
                    Socket::Udp(socket) => api::ax_udp_reuse_addr(&socket.handle) as u32,
                },
                SO_REUSEPORT | SO_KEEPALIVE => 0,
                SO_RCVTIMEO | SO_RCVTIMEO_NEW | SO_SNDTIMEO | SO_SNDTIMEO_NEW => {
                    let timeouts = *socket.timeouts().lock();
                    let timeout = if matches!(optname, SO_RCVTIMEO | SO_RCVTIMEO_NEW) {
                        timeouts.receive
                    } else {
                        timeouts.send
                    };
                    write_socket_timeout(optval_ptr, optlen_ptr, timeout)?;
                    return Ok(0);
                }
                SO_LINGER => {
                    write_optval(optval_ptr, optlen_ptr, &[0u8; 8])?;
                    return Ok(0);
                }
                _ => return Err(linux_err(LinuxError::ENOPROTOOPT)),
            };
            write_optval(optval_ptr, optlen_ptr, &value.to_le_bytes())?;
            Ok(0)
        }
        IPPROTO_TCP => match optname {
            TCP_NODELAY => {
                let nodelay = match &*socket {
                    Socket::Tcp(s) => s.nodelay()?,
                    Socket::Udp(_) => return Err(linux_err(LinuxError::ENOPROTOOPT)),
                };
                write_optval(optval_ptr, optlen_ptr, &(nodelay as u32).to_le_bytes())?;
                Ok(0)
            }
            _ => Err(linux_err(LinuxError::ENOPROTOOPT)),
        },
        _ => Err(linux_err(LinuxError::ENOPROTOOPT)),
    }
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

fn get_socket_error(socket: &Socket, optval_ptr: usize, optlen_ptr: usize) -> AxResult<isize> {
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
    if let Socket::Tcp(tcp) = socket {
        poll_interfaces()?;
        api::ax_tcp_poll(&tcp.handle)?;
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

    let copied = match socket {
        Socket::Tcp(tcp) => api::ax_tcp_copy_connect_error(&tcp.handle, &mut |error| {
            copyout(error.map_or(0, |error| LinuxError::from(AxError::from(error)).code() as i32))
        }),
        Socket::Udp(_) => copyout(0),
    };
    if !copied {
        return Err(AxError::BadAddress);
    }
    Ok(0)
}

// ============================================================
// socketpair(2)
// ============================================================

/// Create two unnamed, connected Unix socket endpoints. Each direction owns
/// an independent stream or datagram queue.
pub fn sys_socketpair(
    domain: usize,
    socktype: usize,
    protocol: usize,
    sv_ptr: usize,
) -> AxResult<isize> {
    let kind = socktype & 0xf;
    if kind > 10 || socktype & !(0xf | SOCK_NONBLOCK | SOCK_CLOEXEC) != 0 {
        return Err(linux_err(LinuxError::EINVAL));
    }
    if domain == AF_INET {
        return Err(linux_err(match (kind, protocol) {
            (SOCK_STREAM, 0 | IPPROTO_TCP) | (SOCK_DGRAM, 0 | IPPROTO_UDP) => LinuxError::EOPNOTSUPP,
            (0 | 4..=10, 0) => LinuxError::ESOCKTNOSUPPORT,
            _ => LinuxError::EPROTONOSUPPORT,
        }));
    }
    if domain != AF_UNIX { return Err(linux_err(LinuxError::EAFNOSUPPORT)); }
    if protocol != 0 && protocol != AF_UNIX { return Err(linux_err(LinuxError::EPROTONOSUPPORT)); }
    let nonblock = socktype & SOCK_NONBLOCK != 0;
    let cloexec = socktype & SOCK_CLOEXEC != 0;
    let make_queue = match kind {
        SOCK_STREAM => MemPipe::new,
        SOCK_DGRAM | 3 => MemPipe::new_datagram_pair_queue, // Unix raw sockets are datagrams.
        _ => return Err(linux_err(LinuxError::ESOCKTNOSUPPORT)),
    };
    let a_to_b = Arc::new(make_queue());
    let b_to_a = Arc::new(make_queue());

    // Both descriptors are ordinary fd-table entries, so `SOCK_CLOEXEC` /
    // `SOCK_NONBLOCK` simply join the access mode.
    let fd_flags = O_RDWR
        | (if cloexec { SOCK_CLOEXEC } else { 0 }) as u32
        | (if nonblock { SOCK_NONBLOCK } else { 0 }) as u32;

    let pcb = crate::task::current_pcb();
    let guard = pcb.lock();
    let mut table = guard.fd_table.lock();
    let limit = guard.nofile_limit();
    let a = table
        .alloc_entry(
            limit, fd_flags,
            alloc::string::String::from("socketpair:[a]"),
            FdKind::SocketPair {
                rx: b_to_a.clone(),
                tx: a_to_b.clone(),
            },
        )
        .ok_or(linux_err(LinuxError::EMFILE))?;
    let Some(b) = table
        .alloc_entry(
            limit, fd_flags,
            alloc::string::String::from("socketpair:[b]"),
            FdKind::SocketPair {
                rx: a_to_b,
                tx: b_to_a,
            },
        )
    else {
        let _ = table.close(a);
        return Err(linux_err(LinuxError::EMFILE));
    };

    let mut bytes = [0u8; 8];
    bytes[0..4].copy_from_slice(&(a as u32).to_le_bytes());
    bytes[4..8].copy_from_slice(&(b as u32).to_le_bytes());

    // Keep both new descriptors private under the table lock until their
    // numbers have been copied out. A partial allocation or copyout error
    // cannot leak one descriptor or accidentally close a reused number.
    if let Err(e) = crate::uaccess::copy_to_user(&mut guard.aspace.lock(), sv_ptr, &bytes) {
        let _ = table.close(a);
        let _ = table.close(b);
        return Err(e);
    }
    Ok(0)
}
