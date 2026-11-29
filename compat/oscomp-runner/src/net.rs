//! Network syscalls: the BSD socket interface, and what it sits on.
//!
//! # Layering
//!
//! ```text
//!   network descriptors in `process::FdTable`
//!     `Socket::{Tcp,Udp}`                     <- this module: the BSD state machine
//!       axstd::net::{TcpListener,TcpStream,UdpSocket}
//!         arceos_api::net                     <- errno-carrying wrappers
//!           axnet / smoltcp 0.12              <- L2-L4
//!             Ethernet + ARP                                (L2)
//!             IPv4 + ICMP echo + fragment reassembly        (L3)
//!             TCP (with a SYN queue) + UDP                  (L4)
//!             axdriver NIC (virtio-net, ...)
//! ```
//!
//! smoltcp provides the protocols; what it does not provide, and what is
//! implemented here, is the *socket* layer on top: the order in which
//! `socket()`/`bind()`/`listen()` are allowed, the listen backlog, the accept
//! queue, `shutdown(SHUT_*)`, `SO_*`/`TCP_NODELAY` options, `iovec` handling for
//! `sendmsg()`/`recvmsg()`, and `sockaddr` marshalling.
//!
//! # Descriptor model
//!
//! A socket is *not* an entry in the file table: it lives in `FdTable::sockets`,
//! because it has descriptor flags (`CLOEXEC`, `NONBLOCK`) but no path and no
//! file offset. [`Socket::from_fd`] refuses file descriptors, `read()`/`write()`
//! fall back to `recv()`/`send()` for sockets, and `FdTable::close()`/`dup2()`
//! know about both tables.
//!
//! `socket()` produces an *unbound* socket with no network object behind it.
//! That object is created by the first call that needs one -- `bind()` for UDP,
//! `listen()` or `connect()` for TCP -- which is what makes
//! `bind(0.0.0.0:PORT)` mean "serve on *that* port" instead of "serve on
//! whatever port `socket()` happened to pick".
//!
//! # Blocking
//!
//! A blocking `accept()`/`recv()` sleeps inside `axnet` (`axtask::yield_now()`
//! until the stack has data), so **no PCB lock may be held across it**. The
//! functions below take the PCB lock only to copy to or from user memory.
//! `SOCK_NONBLOCK` and `fcntl(F_SETFL, O_NONBLOCK)` are pushed down into the
//! socket, so those calls report `EAGAIN` instead of sleeping.
//!
//! # Errors
//!
//! Every failure is reported through [`crate::uaccess::linux_errcode`], i.e. as
//! an exact Linux errno, never `AxError::code()` (the ArceOS numbering differs).
//! The interesting ones here are `EAFNOSUPPORT`, `EPROTONOSUPPORT`,
//! `ENOPROTOOPT`, `EADDRINUSE`, `EISCONN`, `ENOTCONN`, `EDESTADDRREQ`, `EAGAIN`
//! (`O_NONBLOCK`) and `EPIPE` (a write after `shutdown(SHUT_WR)`).

extern crate alloc;

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use axerrno::{AxError, AxResult, LinuxError};
use axstd::net::{
    Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream, UdpSocket as AxUdpSocket,
};
use axstd::sync::Mutex;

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

/// `TCP_NODELAY`
const TCP_NODELAY: usize = 1;

/// `MSG_*` flags. `MSG_NOSIGNAL`/`MSG_DONTROUTE` are accepted and ignored:
/// this kernel has no `SIGPIPE`-delivery to suppress and only one route.
const MSG_OOB: usize = 0x1;
const MSG_PEEK: usize = 0x2;
const MSG_DONTWAIT: usize = 0x40;

/// `sizeof(struct sockaddr_in)`
const SOCKADDR_IN_SIZE: usize = 16;
/// `sizeof(struct msghdr)` on a 64-bit target.
const MSGHDR_SIZE: usize = 56;
/// `sizeof(struct iovec)` on a 64-bit target.
const IOVEC_SIZE: usize = 16;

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

impl Socket {
    /// Create an unbound TCP socket (`socket(AF_INET, SOCK_STREAM, ...)`).
    pub fn tcp(nonblock: bool) -> Self {
        Self::Tcp(TcpSocket::new(nonblock))
    }

    /// Create an unbound UDP socket (`socket(AF_INET, SOCK_DGRAM, ...)`).
    pub fn udp(nonblock: bool) -> Self {
        Self::Udp(UdpSocket::new(nonblock))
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
        let fd = fd_table.alloc_net_fd().ok_or(linux_err(LinuxError::EMFILE))?;
        fd_table.set_socket(fd, Arc::new(self), flags);
        Ok(fd)
    }

    /// Look up a socket by descriptor.
    pub fn from_fd(fd: usize) -> AxResult<Arc<Socket>> {
        socket_of(fd).ok_or(AxError::BadFileDescriptor)
    }

    /// `(readable, writable)` in the `poll(2)` sense.
    ///
    /// Never blocks: if another thread is already sitting inside a blocking
    /// `read()`/`write()` on this socket, its state cannot be inspected without
    /// waiting for it, and the socket is reported as "not ready" (the waiter
    /// simply looks again on its next iteration).
    pub fn poll_state(&self) -> (bool, bool) {
        match self {
            Socket::Tcp(s) => s.poll_state(),
            Socket::Udp(s) => s.poll_state(),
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
            Socket::Tcp(s) => s.recv(buf),
            Socket::Udp(s) => s.recv(buf),
        }
    }

    /// `write(2)` on a socket is `send(2)` without flags.
    pub fn send(&self, buf: &[u8]) -> AxResult<usize> {
        match self {
            Socket::Tcp(s) => s.send(buf),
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

/// TCP side of a socket descriptor.
pub struct TcpSocket {
    state: Mutex<TcpState>,
    /// `O_NONBLOCK`. Kept outside the state machine because it also has to be
    /// remembered for the window between `socket()` and the creation of the
    /// network object.
    nonblock: AtomicBool,
    /// Set by `shutdown(SHUT_RD)`: reads report EOF from now on. smoltcp has no
    /// way to half-close the receive direction (it keeps ACKing and dropping),
    /// so this flag is where that state is kept.
    read_shut: AtomicBool,
}

enum TcpState {
    /// `socket()` returned this descriptor, but nothing has been bound,
    /// connected or listened on yet. `bound` remembers `bind()` so that
    /// `getsockname()` and `listen()` can honour the address the caller asked
    /// for.
    Idle { bound: Option<SocketAddr> },
    Listener(Arc<TcpListener>),
    Stream(Arc<Mutex<TcpStream>>),
    /// `shutdown()` closed the connection while the descriptor stays open:
    /// reads report EOF, writes fail with `EPIPE`.
    Closed,
}

impl TcpSocket {
    fn new(nonblock: bool) -> Self {
        Self {
            state: Mutex::new(TcpState::Idle { bound: None }),
            nonblock: AtomicBool::new(nonblock),
            read_shut: AtomicBool::new(false),
        }
    }

    /// Wrap an already established connection (the result of `accept()`).
    fn from_accepted(stream: TcpStream, nonblock: bool) -> Self {
        if nonblock {
            let _ = stream.set_nonblocking(true);
        }
        Self {
            state: Mutex::new(TcpState::Stream(Arc::new(Mutex::new(stream)))),
            nonblock: AtomicBool::new(nonblock),
            read_shut: AtomicBool::new(false),
        }
    }

    fn is_nonblocking(&self) -> bool {
        self.nonblock.load(Ordering::Acquire)
    }

    fn set_nonblocking(&self, nonblocking: bool) -> AxResult<()> {
        self.nonblock.store(nonblocking, Ordering::Release);
        // Changing the mode takes the per-socket lock (a blocked `read()` holds
        // it). The operation already in flight is not affected by a mode change
        // anyway -- exactly like a blocking `read()` in Linux keeps blocking
        // after another thread sets `O_NONBLOCK`.
        match &*self.state.lock() {
            TcpState::Listener(l) => l.set_nonblocking(nonblocking).map_err(AxError::from),
            TcpState::Stream(s) => s.lock().set_nonblocking(nonblocking).map_err(AxError::from),
            TcpState::Idle { .. } | TcpState::Closed => Ok(()),
        }
    }


    fn poll_state(&self) -> (bool, bool) {
        let read_shut = self.read_shut.load(Ordering::Acquire);
        let Some(state) = self.state.try_lock() else {
            return (read_shut, false);
        };
        match &*state {
            // Nothing to read yet, but a send/connect on a fresh socket does not
            // wait for anything, so it reports writable -- which is what an event
            // loop polling for `POLLOUT` before its first `connect()` expects.
            TcpState::Idle { .. } => (read_shut, true),
            // After a shutdown the socket reports EOF (readable) and refuses
            // writes, which is what `poll` should tell an event loop.
            TcpState::Closed => (true, false),
            TcpState::Listener(l) => l.poll_state().unwrap_or((false, false)),
            TcpState::Stream(s) => match s.try_lock() {
                Some(stream) => stream.poll_state().unwrap_or((false, false)),
                // Somebody is inside a blocking `read()`/`write()` on this
                // socket; asking the stack would mean waiting for them.
                None => (false, false),
            },
        }
    }

    /// `bind(2)`: remember the address. The network object is only created by
    /// `listen()` (or `connect()`), because smoltcp binds a TCP port by
    /// listening on it -- a port that is already taken is therefore reported by
    /// `listen()` (`EADDRINUSE`) rather than here.
    fn bind(&self, addr: SocketAddr) -> AxResult<()> {
        let mut state = self.state.lock();
        match &mut *state {
            TcpState::Idle { bound } => {
                if bound.is_some() {
                    // Linux reports EINVAL for a second bind on a TCP socket.
                    return Err(linux_err(LinuxError::EINVAL));
                }
                *bound = Some(addr);
                Ok(())
            }
            _ => Err(linux_err(LinuxError::EINVAL)),
        }
    }

    /// `listen(2)`: bind (with the address from `bind()`, or `0.0.0.0:0`) and
    /// start accepting into the SYN queue.
    ///
    /// The backlog is accepted and ignored: `axnet` uses a fixed-size SYN queue
    /// (`LISTEN_QUEUE_SIZE`, 512 entries) and offers no way to resize it.
    fn listen(&self, _backlog: usize) -> AxResult<()> {
        let mut state = self.state.lock();
        match &*state {
            TcpState::Idle { bound } => {
                let addr = bound.unwrap_or(UNSPECIFIED_ADDR);
                let listener = TcpListener::bind(addr).map_err(AxError::from)?;
                if self.is_nonblocking() {
                    listener.set_nonblocking(true).map_err(AxError::from)?;
                }
                *state = TcpState::Listener(Arc::new(listener));
                Ok(())
            }
            // Listening twice is a no-op, like Linux.
            TcpState::Listener(_) => Ok(()),
            // EINVAL: the socket is connected or shut down, not a candidate.
            TcpState::Stream(_) | TcpState::Closed => Err(linux_err(LinuxError::EINVAL)),
        }
    }

    /// `accept(2)`: block (unless the listener is non-blocking) until the stack
    /// has established a connection.
    fn accept(&self) -> AxResult<(TcpStream, SocketAddr)> {
        // Clone the listener out and release the lock before blocking, so that
        // `poll()`/`fcntl()` can still look at this socket meanwhile.
        let listener = {
            let state = self.state.lock();
            match &*state {
                TcpState::Listener(l) => l.clone(),
                TcpState::Idle { .. } => return Err(linux_err(LinuxError::EINVAL)),
                TcpState::Stream(_) | TcpState::Closed => {
                    return Err(linux_err(LinuxError::EINVAL))
                }
            }
        };
        listener.accept().map_err(AxError::from)
    }


    /// `connect(2)`.
    ///
    /// A port recorded by `bind()` is *not* used: `axstd`'s
    /// `TcpStream::connect` allocates an ephemeral local port and offers no way
    /// to pin it, so a client that binds before connecting ends up with a
    /// different source port. A client that never binds -- the usual case -- is
    /// unaffected.
    fn connect(&self, addr: SocketAddr) -> AxResult<()> {
        let mut state = self.state.lock();
        match &*state {
            TcpState::Idle { .. } => {
                let stream = TcpStream::connect(addr).map_err(AxError::from)?;
                if self.is_nonblocking() {
                    stream.set_nonblocking(true).map_err(AxError::from)?;
                }
                *state = TcpState::Stream(Arc::new(Mutex::new(stream)));
                Ok(())
            }
            TcpState::Stream(_) | TcpState::Listener(_) => {
                Err(AxError::from(axerrno::AxErrorKind::AlreadyConnected))
            }
            TcpState::Closed => Err(linux_err(LinuxError::EINVAL)),
        }
    }

    /// The connected stream, or the reason there is none.
    fn stream(&self) -> AxResult<Arc<Mutex<TcpStream>>> {
        let state = self.state.lock();
        match &*state {
            TcpState::Stream(s) => Ok(s.clone()),
            TcpState::Closed => Err(AxError::from(axerrno::AxErrorKind::BrokenPipe)),
            TcpState::Idle { .. } | TcpState::Listener(_) => {
                Err(AxError::from(axerrno::AxErrorKind::NotConnected))
            }
        }
    }

    fn send(&self, buf: &[u8]) -> AxResult<usize> {
        use axstd::io::Write;
        let stream = self.stream()?;
        let mut stream = stream.lock();
        stream.write(buf).map_err(AxError::from)
    }

    fn recv(&self, buf: &mut [u8]) -> AxResult<usize> {
        use axstd::io::Read;
        if self.read_shut.load(Ordering::Acquire) {
            return Ok(0);
        }
        let stream = self.stream()?;
        let mut stream = stream.lock();
        stream.read(buf).map_err(AxError::from)
    }

    /// `shutdown(2)`.
    ///
    /// `SHUT_WR` is implemented by closing the connection: smoltcp cannot close
    /// only the sending direction while keeping the receive direction open, so
    /// `SHUT_WR` behaves like `SHUT_RDWR` from this side. `SHUT_RD` is purely
    /// local (see [`Self::read_shut`]).
    fn shutdown(&self, how: usize) -> AxResult<()> {
        match how {
            SHUT_RD => {
                self.read_shut.store(true, Ordering::Release);
                Ok(())
            }
            SHUT_WR | SHUT_RDWR => {
                let mut state = self.state.lock();
                if let TcpState::Stream(s) = &*state {
                    let _ = s.lock().shutdown();
                }
                self.read_shut.store(true, Ordering::Release);
                *state = TcpState::Closed;
                Ok(())
            }
            _ => Err(linux_err(LinuxError::EINVAL)),
        }
    }

    fn local_addr(&self) -> Option<SocketAddr> {
        match &*self.state.try_lock()? {
            // An unbound socket has no address yet; Linux reports 0.0.0.0:0.
            TcpState::Idle { bound } => Some(bound.unwrap_or(UNSPECIFIED_ADDR)),
            TcpState::Listener(l) => l.local_addr().ok(),
            TcpState::Stream(s) => s.try_lock()?.local_addr().ok(),
            TcpState::Closed => None,
        }
    }

    fn peer_addr(&self) -> Option<SocketAddr> {
        match &*self.state.try_lock()? {
            TcpState::Stream(s) => s.try_lock()?.peer_addr().ok(),
            _ => None,
        }
    }

    fn is_listener(&self) -> bool {
        matches!(&*self.state.lock(), TcpState::Listener(_))
    }

    /// Set `TCP_NODELAY` (`true` disables Nagle's algorithm).
    fn set_nodelay(&self, nodelay: bool) -> AxResult<()> {
        let stream = self.stream()?;
        let stream = stream.lock();
        stream.set_nodelay(nodelay).map_err(AxError::from)
    }

    /// Read `TCP_NODELAY`.
    fn nodelay(&self) -> AxResult<bool> {
        let stream = self.stream()?;
        let stream = stream.lock();
        stream.nodelay().map_err(AxError::from)
    }
}


// ============================================================
// UDP
// ============================================================

/// UDP side of a socket descriptor.
pub struct UdpSocket {
    state: Mutex<UdpState>,
    /// `O_NONBLOCK`, remembered across the lazy bind in [`UdpSocket::bound`].
    nonblock: AtomicBool,
}

enum UdpState {
    /// `socket()` returned this descriptor but `bind()` has not run yet.
    Idle { bound: Option<SocketAddr> },
    Bound(Arc<AxUdpSocket>),
}

impl UdpSocket {
    fn new(nonblock: bool) -> Self {
        Self {
            state: Mutex::new(UdpState::Idle { bound: None }),
            nonblock: AtomicBool::new(nonblock),
        }
    }

    fn is_nonblocking(&self) -> bool {
        self.nonblock.load(Ordering::Acquire)
    }

    fn set_nonblocking(&self, nonblocking: bool) -> AxResult<()> {
        self.nonblock.store(nonblocking, Ordering::Release);
        let state = self.state.lock();
        if let UdpState::Bound(s) = &*state {
            s.set_nonblocking(nonblocking).map_err(AxError::from)?;
        }
        Ok(())
    }

    fn poll_state(&self) -> (bool, bool) {
        let Some(state) = self.state.try_lock() else {
            return (false, false);
        };
        match &*state {
            // An unbound datagram socket has nothing to read, but sending simply
            // binds it on the fly, so it is reported as writable.
            UdpState::Idle { .. } => (false, true),
            UdpState::Bound(s) => s.poll_state().unwrap_or((false, false)),
        }
    }

    /// `bind(2)`: create the UDP socket on the requested address right away.
    ///
    /// Unlike TCP there is no "listen later" step, so a duplicate port is
    /// reported here, as `EADDRINUSE`, by smoltcp.
    fn bind(&self, addr: SocketAddr) -> AxResult<()> {
        let mut state = self.state.lock();
        match &*state {
            UdpState::Idle { bound: None } => {
                let socket = AxUdpSocket::bind(addr).map_err(AxError::from)?;
                if self.is_nonblocking() {
                    socket.set_nonblocking(true).map_err(AxError::from)?;
                }
                *state = UdpState::Bound(Arc::new(socket));
                Ok(())
            }
            // Already bound: Linux reports EINVAL for a second bind.
            _ => Err(linux_err(LinuxError::EINVAL)),
        }
    }

    /// The bound socket, binding it to `0.0.0.0:0` on first use.
    ///
    /// Linux implicitly binds an unbound UDP socket the first time it sends or
    /// receives, picking an ephemeral port; that is what makes
    /// `getsockname()` after the first `sendto()` report a real port.
    fn bound(&self) -> AxResult<Arc<AxUdpSocket>> {
        let mut state = self.state.lock();
        match &*state {
            UdpState::Bound(s) => Ok(s.clone()),
            UdpState::Idle { bound } => {
                let socket =
                    AxUdpSocket::bind(bound.unwrap_or(UNSPECIFIED_ADDR)).map_err(AxError::from)?;
                if self.is_nonblocking() {
                    socket.set_nonblocking(true).map_err(AxError::from)?;
                }
                let socket = Arc::new(socket);
                *state = UdpState::Bound(socket.clone());
                Ok(socket)
            }
        }
    }

    fn send_to(&self, buf: &[u8], addr: SocketAddr) -> AxResult<usize> {
        let socket = self.bound()?;
        socket.send_to(buf, addr).map_err(AxError::from)
    }

    fn send(&self, buf: &[u8]) -> AxResult<usize> {
        let socket = self.bound()?;
        socket.send(buf).map_err(AxError::from)
    }

    fn recv_from(&self, buf: &mut [u8]) -> AxResult<(usize, SocketAddr)> {
        let socket = self.bound()?;
        socket.recv_from(buf).map_err(AxError::from)
    }

    fn peek_from(&self, buf: &mut [u8]) -> AxResult<(usize, SocketAddr)> {
        let socket = self.bound()?;
        socket.peek_from(buf).map_err(AxError::from)
    }

    fn recv(&self, buf: &mut [u8]) -> AxResult<usize> {
        let socket = self.bound()?;
        socket.recv(buf).map_err(AxError::from)
    }

    fn local_addr(&self) -> Option<SocketAddr> {
        match &*self.state.try_lock()? {
            UdpState::Idle { bound } => Some(bound.unwrap_or(UNSPECIFIED_ADDR)),
            UdpState::Bound(s) => s.local_addr().ok(),
        }
    }

    fn peer_addr(&self) -> Option<SocketAddr> {
        match &*self.state.try_lock()? {
            UdpState::Idle { .. } => None,
            UdpState::Bound(s) => s.peer_addr().ok(),
        }
    }

    fn connect(&self, addr: SocketAddr) -> AxResult<()> {
        let socket = self.bound()?;
        socket.connect(addr).map_err(AxError::from)
    }

    /// `shutdown(2)` on a datagram socket is a no-op in Linux: there is no
    /// connection to tear down. Accept the call so that code that shuts every
    /// socket down unconditionally keeps working.
    fn shutdown(&self, how: usize) -> AxResult<()> {
        if how > SHUT_RDWR {
            return Err(linux_err(LinuxError::EINVAL));
        }
        Ok(())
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

/// Write a socket option value back, honouring `socklen_t *optlen` as an in/out
/// parameter: it caps how much is written and is updated to what was written.
fn write_optval(optval: usize, optlen_ptr: usize, value: &[u8]) -> AxResult<()> {
    let cap = if optlen_ptr != 0 {
        let raw = read_user(optlen_ptr, 4)?;
        u32::from_le_bytes(raw[..4].try_into().unwrap()) as usize
    } else {
        value.len()
    };
    let n = cap.min(value.len());
    if optval != 0 && n > 0 {
        write_user(optval, &value[..n])?;
    }
    if optlen_ptr != 0 {
        write_user(optlen_ptr, &(n as u32).to_le_bytes())?;
    }
    Ok(())
}

/// Values reported by `getsockopt(SO_SNDBUF/SO_RCVBUF)`: `axnet` sizes both the
/// TCP and the UDP buffers to 64 KiB when the socket is created.
const SOCKET_BUFFER_CAPACITY: usize = 64 * 1024;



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
    let (stream, peer) = match &*Socket::from_fd(fd)? {
        Socket::Tcp(s) => s.accept()?,
        Socket::Udp(_) => return Err(linux_err(LinuxError::EOPNOTSUPP)),
    };

    let nonblock = flags & SOCK_NONBLOCK != 0;
    let mut new_flags = O_RDWR;
    if flags & SOCK_CLOEXEC != 0 {
        new_flags |= SOCK_CLOEXEC as u32;
    }
    if nonblock {
        new_flags |= SOCK_NONBLOCK as u32;
    }

    let new_fd = Socket::Tcp(TcpSocket::from_accepted(stream, nonblock)).add_to_fd_table(new_flags)?;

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

/// Run `f` with the socket temporarily non-blocking when `MSG_DONTWAIT` is set.
///
/// The flag has to affect this one call only, so the previous mode is restored
/// afterwards, even when `f` fails.
fn with_dontwait<T>(socket: &Socket, flags: usize, f: impl FnOnce() -> AxResult<T>) -> AxResult<T> {
    if flags & MSG_DONTWAIT == 0 {
        return f();
    }
    let was_blocking = !socket.is_nonblocking();
    socket.set_nonblocking(true)?;
    let result = f();
    if was_blocking {
        let _ = socket.set_nonblocking(false);
    }
    result
}

/// Common tail of `send(2)`, `sendto(2)` and `sendmsg(2)`.
fn send_bytes(
    fd: usize,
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
    let socket = Socket::from_fd(fd)?;
    with_dontwait(&socket, flags, || match &*socket {
        Socket::Tcp(s) => {
            if addr_ptr != 0 {
                // `sendto` on an established connection must not name a peer.
                return Err(AxError::from(axerrno::AxErrorKind::AlreadyConnected));
            }
            Ok(s.send(buf)? as isize)
        }
        Socket::Udp(s) => {
            if addr_ptr != 0 {
                let addr = read_sockaddr(addr_ptr, addrlen)?;
                Ok(s.send_to(buf, addr)? as isize)
            } else if s.peer_addr().is_none() {
                // `send` without a peer: Linux asks for a destination address.
                Err(linux_err(LinuxError::EDESTADDRREQ))
            } else {
                Ok(s.send(buf)? as isize)
            }
        }
    })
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
    let socket = Socket::from_fd(fd)?;
    let mut buf = alloc::vec![0u8; len];
    let peek = flags & MSG_PEEK != 0;
    let (n, peer) = with_dontwait(&socket, flags, || match &*socket {
        Socket::Tcp(s) => {
            if peek {
                // smoltcp's TCP socket can only *consume* data; a real peek
                // would have to keep a copy here. Refuse instead of quietly
                // consuming the bytes the caller wanted to look at.
                return Err(linux_err(LinuxError::EOPNOTSUPP));
            }
            let n = s.recv(&mut buf)?;
            Ok((n, s.peer_addr()))
        }
        Socket::Udp(s) => {
            if peek {
                let (n, addr) = s.peek_from(&mut buf)?;
                Ok((n, Some(addr)))
            } else {
                let (n, addr) = s.recv_from(&mut buf)?;
                Ok((n, Some(addr)))
            }
        }
    })?;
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
    if len == 0 {
        // A zero-length send never looks at the buffer, so a `NULL` is fine.
        return Ok(0);
    }
    let buf = read_user(buf_ptr, len)?;
    send_bytes(fd, &buf, flags, addr_ptr, addrlen)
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
    if len == 0 {
        // `recv(fd, buf, 0, ...)` is a successful no-op, not an error.
        return Ok(0);
    }
    // Reject an unwritable buffer *before* blocking and consuming a datagram.
    crate::uaccess::check_user_range(buf_ptr, len)?;

    let (data, n, peer) = recv_message(fd, len, flags)?;
    if n > 0 {
        write_user(buf_ptr, &data[..n])?;
    }
    write_sockaddr_out(addr_ptr, addrlen_ptr, peer)?;
    Ok(n as isize)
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

    let mut buf = Vec::new();
    for (base, len) in iovs {
        if len == 0 {
            continue;
        }
        buf.extend_from_slice(&read_user(base, len)?);
    }
    if buf.is_empty() {
        return Ok(0);
    }
    send_bytes(fd, &buf, flags, hdr.name, hdr.namelen)
}

/// `recvmsg(2)`: receive one message and scatter it over the `iovec` array.
pub fn sys_recvmsg(fd: usize, msg_ptr: usize, flags: usize) -> AxResult<isize> {
    let hdr = read_msghdr(msg_ptr)?;
    let iovs = read_iovecs(hdr.iov, hdr.iovlen)?;
    let total: usize = iovs.iter().map(|(_, len)| *len).sum();
    if total == 0 {
        return Ok(0);
    }
    // Every destination has to be writable before a datagram is consumed.
    for (base, len) in &iovs {
        crate::uaccess::check_user_range(*base, *len)?;
    }

    let (data, n, peer) = recv_message(fd, total, flags)?;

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
    // No ancillary data is ever produced, so `msg_controllen` becomes 0, and the
    // returned `msg_flags` are 0 as well (no `MSG_TRUNC`/`MSG_EOR` here).
    write_user(msg_ptr + 8, &namelen.to_le_bytes())?;
    write_user(msg_ptr + 40, &0u64.to_le_bytes())?;
    write_user(msg_ptr + 48, &0u32.to_le_bytes())?;
    Ok(n as isize)
}


// ============================================================
// shutdown / getsockname / getpeername
// ============================================================

/// `shutdown(2)`: close one or both directions of a connection.
pub fn sys_shutdown(fd: usize, how: usize) -> AxResult<isize> {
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
/// Only the options that change behaviour are implemented for real
/// (`TCP_NODELAY`); the rest are accepted and remembered as advisory, because
/// `axnet` sizes its buffers when the socket is created and has no keepalive or
/// timeout machinery. Accepting them matters: a program that sets
/// `SO_REUSEADDR` on every socket must not fail.
pub fn sys_setsockopt(
    fd: usize,
    level: usize,
    optname: usize,
    optval_ptr: usize,
    optlen: usize,
) -> AxResult<isize> {
    let socket = Socket::from_fd(fd)?;
    match level {
        SOL_SOCKET => match optname {
            SO_REUSEADDR | SO_REUSEPORT | SO_KEEPALIVE | SO_RCVTIMEO | SO_SNDTIMEO | SO_RCVBUF
            | SO_SNDBUF | SO_LINGER => Ok(0),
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
/// `SO_ERROR`, the buffer sizes and `TCP_NODELAY`); anything else is
/// `ENOPROTOOPT`.
pub fn sys_getsockopt(
    fd: usize,
    level: usize,
    optname: usize,
    optval_ptr: usize,
    optlen_ptr: usize,
) -> AxResult<isize> {
    let socket = Socket::from_fd(fd)?;
    match level {
        SOL_SOCKET => {
            let value = match optname {
                SO_TYPE => socket.sock_type() as u32,
                SO_DOMAIN => AF_INET as u32,
                SO_PROTOCOL => socket.protocol() as u32,
                // No asynchronous errors are ever latched here: every failure is
                // reported synchronously by the call that caused it.
                SO_ERROR => 0,
                SO_ACCEPTCONN => match &*socket {
                    Socket::Tcp(s) => s.is_listener() as u32,
                    Socket::Udp(_) => 0,
                },
                SO_SNDBUF | SO_RCVBUF => SOCKET_BUFFER_CAPACITY as u32,
                SO_REUSEADDR | SO_REUSEPORT | SO_KEEPALIVE => 0,
                // `struct timeval` (16 bytes) / `struct linger` (8 bytes), both
                // zero: "no timeout", "no lingering".
                SO_RCVTIMEO | SO_SNDTIMEO => {
                    write_optval(optval_ptr, optlen_ptr, &[0u8; 16])?;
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


// ============================================================
// socketpair(2)
// ============================================================

/// `socketpair(2)`: a connected `AF_UNIX` pair backed by two in-kernel byte
/// queues; each endpoint can both read and write.
///
/// This is the one `AF_UNIX` facility available: named `AF_UNIX` sockets would
/// need a filesystem namespace for addresses, but a connected pair needs none,
/// and `socketpair()` is what `ssh`, `expect` and friends actually use.
pub fn sys_socketpair(
    domain: usize,
    socktype: usize,
    _protocol: usize,
    sv_ptr: usize,
) -> AxResult<isize> {
    if domain != AF_UNIX {
        return Err(linux_err(LinuxError::EAFNOSUPPORT));
    }
    let nonblock = socktype & SOCK_NONBLOCK != 0;
    let cloexec = socktype & SOCK_CLOEXEC != 0;
    if socktype & !(SOCK_NONBLOCK | SOCK_CLOEXEC) != SOCK_STREAM {
        return Err(linux_err(LinuxError::EPROTONOSUPPORT));
    }

    let a_to_b = Arc::new(MemPipe::new());
    let b_to_a = Arc::new(MemPipe::new());

    // Both descriptors are ordinary fd-table entries, so `SOCK_CLOEXEC` /
    // `SOCK_NONBLOCK` simply join the access mode.
    let fd_flags = O_RDWR
        | (if cloexec { SOCK_CLOEXEC } else { 0 }) as u32
        | (if nonblock { SOCK_NONBLOCK } else { 0 }) as u32;

    let pcb = crate::task::current_pcb();
    let (a, b) = {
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
            .ok_or(linux_err(LinuxError::EMFILE))?;
        let b = table
            .alloc_entry(
                fd_flags,
                alloc::string::String::from("socketpair:[b]"),
                FdKind::SocketPair {
                    rx: a_to_b,
                    tx: b_to_a,
                },
            )
            .ok_or(linux_err(LinuxError::EMFILE))?;
        (a, b)
    };

    let mut bytes = [0u8; 8];
    bytes[0..4].copy_from_slice(&(a as u32).to_le_bytes());
    bytes[4..8].copy_from_slice(&(b as u32).to_le_bytes());

    // `sv` is validated last, after both descriptors exist, so that a bad
    // pointer is reported as `EFAULT` exactly once; the descriptors are then
    // released again, leaving no half-installed pair behind.
    let copied = {
        let guard = pcb.lock();
        crate::uaccess::copy_to_user(&mut guard.aspace.lock(), sv_ptr, &bytes)
    };
    if let Err(e) = copied {
        let guard = pcb.lock();
        let mut table = guard.fd_table.lock();
        let _ = table.close(a);
        let _ = table.close(b);
        return Err(e);
    }
    Ok(0)
}

